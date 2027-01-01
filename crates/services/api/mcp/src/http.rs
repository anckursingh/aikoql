//! HTTP surface: REST/graph endpoints, login/sessions, Prometheus metrics,
//! and the metrics listener.
//! Extracted from main.rs (R7 modularization). No behavior changes.

use crate::helpers::*;
use crate::tools::*;
use crate::{
    api_rest, error, graph_ui, info, json, studio, thread, warn, Arc, Direction, ExtensionMap,
    GraphEngineApi, HashMap, HashSet, HttpSession, Instant, Kernel, KnowledgeContext,
    KnowledgeObject, LifecycleState, Metadata, Mutex, OnceLock, OntologyDef, OntologyRegistry,
    Origin, PropertyMap, Read, ReferentialPolicy, RememberRequest, Subject, TcpListener, TcpStream,
    TraverseQuery, Value, Write, J, KOID, ONTOLOGY_TYPE, SERVER_START,
};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::RwLock;
use std::time::Duration;

const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_REQUEST_DEADLINE: Duration = Duration::from_secs(30);
const HTTP_READ_CHUNK: usize = 8192;

pub(crate) struct HttpConnectionPermit(Arc<AtomicUsize>);

impl HttpConnectionPermit {
    fn acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut count = counter.load(Ordering::Acquire);
        loop {
            if count >= limit {
                return None;
            }
            match counter.compare_exchange_weak(
                count,
                count + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self(counter.clone())),
                Err(current) => count = current,
            }
        }
    }
}

impl Drop for HttpConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

use aikoql_kernel::metric_exec::{ExecError, IndexBudget};

// ---- S-8 (POC-4): hot-reloadable compile-time ontology ----

/// The process-wide ontology slot: the startup load, the studio's
/// Auto-Discover, and REST Ontology remembers all republish through here;
/// `aikoql_endpoint` prefers it over the startup snapshot it is handed.
static ONTOLOGY_SLOT: OnceLock<RwLock<Arc<OntologyRegistry>>> = OnceLock::new();

/// Tests that install into (or read back from) the process-wide registry slot
/// take this lock: parallel tests would otherwise overwrite each other's slot
/// between a publish and its assertion.
#[cfg(test)]
pub(crate) fn ontology_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn install_ontology(reg: Arc<OntologyRegistry>) {
    match ONTOLOGY_SLOT.get() {
        Some(slot) => {
            // justified: RwLock poison is unrecoverable
            *slot.write().unwrap() = reg;
        }
        None => {
            let _ = ONTOLOGY_SLOT.set(RwLock::new(reg));
        }
    }
}

pub(crate) fn current_ontology() -> Option<Arc<OntologyRegistry>> {
    ONTOLOGY_SLOT.get().map(|slot| slot.read().unwrap().clone()) // justified: poison is unrecoverable
}

/// Per-tenant compile registries: only tenants that have an Ontology KO of
/// their own appear here (so the map is bounded by those tenants, never by
/// the tenant strings callers send). Replaced wholesale by
/// [`refresh_ontologies`].
static TENANT_ONTOLOGIES: OnceLock<RwLock<HashMap<String, Arc<OntologyRegistry>>>> =
    OnceLock::new();

/// A tenant's stored ontology as a compile registry. One the decoder refuses
/// gives the tenant an empty registry (see `refresh_ontologies`), and says so as a warning.
fn decode_registry(ko: &KnowledgeObject, tenant: &str) -> Option<Arc<OntologyRegistry>> {
    let def = OntologyDef::from_ko(ko)
        .inspect_err(|e| warn!(tenant = %tenant, koid = %ko.koid.to_hex(), error = %e,
            "tenant ontology failed to decode — the tenant compiles against an empty ontology until it is fixed"))
        .ok()?;
    OntologyRegistry::new(def)
        .inspect_err(|e| warn!(tenant = %tenant, error = %e, "tenant ontology registry failed to initialize"))
        .ok()
        .map(|r| Arc::new(r.with_identity(aikoql_kernel::knowledge::ontology::OntologyIdentity::of(ko))))
}

/// Republish every compile registry from the stored Ontology KOs: the global
/// one and each tenant's own. Called at startup and after any ontology write.
pub(crate) fn refresh_ontologies(k: &Kernel) {
    // one at a time, reading and installing under one lock: a refresh that read the store before
    // a newer save would otherwise install after the newer one's refresh and hide that save
    static REFRESH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_refresh_at_a_time = REFRESH.lock().unwrap_or_else(|e| e.into_inner());
    let global = load_ontology_registry(k);
    let subj = Subject::with_roles("system", &["admin"]).internal();
    let tenants: std::collections::BTreeSet<String> = k
        .scan_by_type(&subj, ONTOLOGY_TYPE)
        .map(|kos| {
            kos.into_iter()
                .filter_map(|ko| ko.metadata.tenant)
                .collect()
        })
        .unwrap_or_default();
    let mut map = HashMap::new();
    for t in tenants {
        // a tenant with an ontology of its own that is refused, or whose activated version is gone,
        // compiles against an empty one, never the global one: its queries must not silently change
        // meaning
        let reg = active_ontology_for(k, Some(&t))
            .and_then(|(ko, _)| decode_registry(&ko, &t))
            .unwrap_or_else(|| {
                warn!(tenant = %t, "tenant ontology has no readable active version — the tenant compiles against an empty ontology until it is fixed");
                Arc::new(OntologyRegistry::empty())
            });
        map.insert(t, reg);
    }
    #[cfg(test)]
    {
        let hook = AFTER_REFRESH_SCAN.lock().unwrap().take(); // released before it runs
        if let Some(hook) = hook {
            hook();
        }
    }
    install_ontology(global);
    let slot = TENANT_ONTOLOGIES.get_or_init(|| RwLock::new(HashMap::new()));
    *slot.write().unwrap() = map; // justified: RwLock poison is unrecoverable
}

/// Runs once, in the next refresh, between reading the stored ontologies and installing them.
#[cfg(test)]
pub(crate) static AFTER_REFRESH_SCAN: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

/// The registry a query for `tenant` compiles against: that tenant's own
/// ontology when it has saved one (an empty one if its own is refused), else
/// the process-wide (untenanted) one.
/// A lookup for any other tenant string reads, and caches, nothing.
pub(crate) fn registry_for(tenant: Option<&str>) -> Option<Arc<OntologyRegistry>> {
    if let Some(t) = tenant {
        let own = TENANT_ONTOLOGIES
            .get()
            .and_then(|slot| slot.read().unwrap().get(t).cloned()); // justified: poison is unrecoverable
        if own.is_some() {
            return own;
        }
    }
    current_ontology()
}

/// Strict tenant-scoped registry lookup (P1-5): returns `None` when `tenant`
/// is `Some(t)` and `t` has no ontology of its own — never falls back to the
/// global/untenanted ontology.
pub(crate) fn registry_for_strict(tenant: Option<&str>) -> Option<Arc<OntologyRegistry>> {
    match tenant {
        Some(t) => TENANT_ONTOLOGIES
            .get()
            .and_then(|slot| slot.read().unwrap().get(t).cloned()), // justified: poison is unrecoverable
        None => current_ontology(),
    }
}

/// How many per-tenant registries are held (bounded by tenants that have an
/// ontology — never by the tenant strings callers supply).
#[cfg(test)]
pub(crate) fn tenant_registry_count() -> usize {
    TENANT_ONTOLOGIES
        .get()
        .map_or(0, |slot| slot.read().unwrap().len()) // justified: poison is unrecoverable
}

/// The ontology the compiler uses, and the one Studio shows: the newest
/// *manual* untenanted Ontology KO, else the newest auto-discovered one. A
/// tenant's own ontology is never the process-wide one. Returns the KO and
/// its source ("manual" | "auto-discovered").
pub(crate) fn active_ontology(k: &Kernel) -> Option<(KnowledgeObject, &'static str)> {
    active_ontology_for(k, None)
}

/// The same selection within one scope: `None` = the untenanted (global)
/// ontologies, `Some(t)` = tenant `t`'s own. An ontology publication activated counts only at
/// the exact version the kernel's active record names, never a later one written around it.
/// A lookup that fails reads as no ontology here; a metric question uses
/// [`active_ontology_bounded`], which reports it.
pub(crate) fn active_ontology_result(
    k: &Kernel,
    tenant: Option<&str>,
) -> Result<Option<(KnowledgeObject, &'static str)>, String> {
    let subj = Subject::with_roles("system", &["admin"]).internal();
    let mut scan = |ty: &str| {
        Ok(k.scan_by_type(&subj, ty)
            .map_err(ExecError::Kernel)?
            .into_iter()
            .filter(|ko| ko.metadata.tenant.as_deref() == tenant)
            .collect())
    };
    select_in_scope(k, tenant, None, &mut scan).map_err(|e| format!("{e:?}"))
}

pub(crate) fn active_ontology_for(
    k: &Kernel,
    tenant: Option<&str>,
) -> Option<(KnowledgeObject, &'static str)> {
    active_ontology_result(k, tenant).ok().flatten()
}

/// The scope's active ontology as of snapshot `snap` (now when none), with no limit on the
/// lookup and a failure read as no ontology. For tests and tools that need no bound.
#[cfg(test)]
pub(crate) fn active_ontology_for_at(
    k: &Kernel,
    tenant: Option<&str>,
    snap: Option<u64>,
) -> Option<(KnowledgeObject, &'static str)> {
    let unbounded = aikoql_kernel::metric_exec::Limits {
        deadline_ms: None,
        max_index_entries: usize::MAX,
        ..Default::default()
    };
    let mut budget = IndexBudget::start(&unbounded, None);
    let snap = snap.unwrap_or_else(|| k.snapshot_now());
    active_ontology_bounded(k, tenant, snap, &mut budget)
        .ok()
        .flatten()
}

/// The scope's active ontology as of snapshot `snap`: the activation records, the ontology heads
/// and the versions are all read at it, so a metric answer can name the ontology that was active
/// at the snapshot its rows were read at. The two governed type indexes are walked a page at a
/// time under `budget` (the question's deadline and index cap, the tenant's own entries only);
/// a failed read is an error, never "no ontology". Governed records are never re-typed, forgotten
/// or erased, so walking their index live finds every record the snapshot holds.
pub(crate) fn active_ontology_bounded(
    k: &Kernel,
    tenant: Option<&str>,
    snap: u64,
    budget: &mut IndexBudget,
) -> Result<Option<(KnowledgeObject, &'static str)>, ExecError> {
    let subj = Subject::with_roles("system", &["admin"]).internal();
    let mut scan = |ty: &str| budget.scan_at(k, &subj, ty, tenant, snap);
    select_in_scope(k, tenant, Some(snap), &mut scan)
}

/// The active ontology among the scope's activation records and ontology heads, as `scan` reads
/// them (each already of the scope). An activation record that does not decode, or a history
/// that cannot be read, is an error: neither stands in for the version the kernel activated.
fn select_in_scope(
    k: &Kernel,
    tenant: Option<&str>,
    snap: Option<u64>,
    scan: &mut dyn FnMut(&str) -> Result<Vec<KnowledgeObject>, ExecError>,
) -> Result<Option<(KnowledgeObject, &'static str)>, ExecError> {
    use aikoql_kernel::knowledge::governance::{ActiveOntology, ACTIVE_ONTOLOGY_TYPE};
    let subj = Subject::with_roles("system", &["admin"]).internal();
    let records: Vec<(ActiveOntology, u64)> = scan(ACTIVE_ONTOLOGY_TYPE)?
        .iter()
        .map(|record| ActiveOntology::of(record).map(|active| (active, record.commit_ts)))
        .collect::<Result<_, _>>()
        .map_err(ExecError::Kernel)?;
    // from the records, not from what loads: an activated ontology whose version is gone is left
    // out, never brought back at its head
    let activated: std::collections::BTreeSet<KOID> =
        records.iter().map(|(active, _)| active.ontology).collect();
    let mut heads: std::collections::BTreeMap<KOID, KnowledgeObject> = scan(ONTOLOGY_TYPE)?
        .into_iter()
        .map(|ko| (ko.koid, ko))
        .collect();
    let mut kos: Vec<KnowledgeObject> = Vec::with_capacity(records.len());
    let mut lost = false;
    for (a, activated_at) in &records {
        let found = match heads.remove(&a.ontology) {
            // publication moves the record with every version, so the head is the usual answer
            Some(head) if head.version == a.version => Some(head),
            // A restore or an older unactivated edit may leave the pointer
            // behind the head. The activation commit pins one point read;
            // history() would decode every version before selecting it.
            _ => match k.get_at(subj.clone(), &a.ontology, *activated_at) {
                Ok(ko)
                    if ko.version == a.version
                        && ko.metadata.tenant.as_deref() == tenant
                        && snap.is_none_or(|s| ko.commit_ts <= s) =>
                {
                    Some(ko)
                }
                Ok(_) | Err(aikoql_kernel::KError::NotFound(_)) => None,
                Err(error) => return Err(ExecError::Kernel(error)),
            },
        };
        match found {
            Some(ko) => kos.push(ko),
            None => lost = true,
        }
    }
    if lost && kos.is_empty() {
        return Err(ExecError::Kernel(aikoql_kernel::KError::Store(
            "the active ontology version can't be read".into(),
        )));
    }
    // an activated version that is gone is never stood in for by an ontology no publication
    // activated; a readable activated one (a later save) still serves the scope
    if !lost {
        kos.extend(
            heads
                .into_values()
                .filter(|ko| !activated.contains(&ko.koid)),
        );
    }
    Ok(select_active(&kos, &activated).map(|(ko, source)| (ko.clone(), source)))
}

/// The active ontology among one scope's Ontology KOs: a manual one (no `auto-discovered` tag) before
/// a discovered one, then one publication activated before one it never did, then the newest
/// commit, then the highest KOID, so the scan order never decides.
pub(crate) fn select_active<'a>(
    kos: &'a [KnowledgeObject],
    activated: &std::collections::BTreeSet<KOID>,
) -> Option<(&'a KnowledgeObject, &'static str)> {
    let manual = |ko: &KnowledgeObject| !ko.metadata.tags.iter().any(|t| t == "auto-discovered");
    let ko = kos.iter().max_by_key(|ko| {
        (
            manual(ko),
            activated.contains(&ko.koid),
            ko.commit_ts,
            ko.koid,
        )
    })?;
    Some((
        ko,
        if manual(ko) {
            "manual"
        } else {
            "auto-discovered"
        },
    ))
}

/// Refuses an ontology save into `tenant`'s scope while any of its ontologies is stored with a
/// schema version newer than this server writes. A save may create a new object rather than update
/// the newer one; once selected, that object would hide the newer ontology.
pub(crate) fn refuse_newer_ontology_in_scope(
    k: &Kernel,
    tenant: Option<&str>,
) -> Result<(), String> {
    let subj = Subject::with_roles("system", &["admin"]).internal();
    for ko in k
        .scan_by_type(&subj, ONTOLOGY_TYPE)
        .map_err(|e| e.to_string())?
    {
        if ko.metadata.tenant.as_deref() == tenant {
            aikoql_kernel::knowledge::ontology::refuse_newer_ontology(
                &ko,
                k.known_ontology_schema(),
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub(crate) fn load_ontology_registry(k: &Kernel) -> Arc<OntologyRegistry> {
    let Some((candidate, source)) = active_ontology(k) else {
        info!("no ontology KO found — using empty registry");
        return Arc::new(OntologyRegistry::empty());
    };
    match OntologyDef::from_ko(&candidate) {
        Ok(def) => {
            info!(namespace = %def.namespace, version = %def.version,
                  classes = def.classes.len(),
                  mappings = def.mappings.len(),
                  source = source,
                  "ontology loaded");
            match OntologyRegistry::new(def) {
                Ok(r) => Arc::new(r.with_identity(
                    aikoql_kernel::knowledge::ontology::OntologyIdentity::of(&candidate),
                )),
                Err(e) => {
                    warn!(error = %e, "ontology registry failed to initialize — using empty registry");
                    Arc::new(OntologyRegistry::empty())
                }
            }
        }
        Err(e) => {
            warn!(koid = %candidate.koid.to_hex(), error = %e,
                  "ontology KO found but failed to decode — using empty registry until it is fixed");
            Arc::new(OntologyRegistry::empty())
        }
    }
}

pub(crate) fn serve_metrics(
    kernel: Arc<Kernel>,
    ontology: Arc<OntologyRegistry>,
    addr: &str,
    db_path: &Arc<String>,
    max_http_connections: usize,
    rate_limit: Arc<Mutex<crate::rate_limiter::RateLimiter>>,
    auth: Arc<AuthResolver>,
    admin: Option<Arc<dyn aikoql_storage_v2::engine::StorageAdminApi>>,
    tls: Option<Arc<rustls::ServerConfig>>,
    mcp: Option<Arc<crate::mcp_http::McpHttp>>,
) {
    let listener = match TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) => {
            error!(%addr, %e, "metrics server bind failed");
            return;
        }
    };
    // Logged only once the socket is bound and listening — the "started" line
    // in spawn_metrics precedes the bind, so it cannot gate a client.
    info!(addr = %addr, "metrics HTTP server listening");
    let sessions: Arc<Mutex<HashMap<String, HttpSession>>> = Arc::new(Mutex::new(HashMap::new()));
    let active = Arc::new(AtomicUsize::new(0));
    let active_streams = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        match stream {
            Ok(mut s) => {
                let Some(permit) = HttpConnectionPermit::acquire(&active, max_http_connections)
                else {
                    if tls.is_none() {
                        let _ = s.set_write_timeout(Some(HTTP_READ_TIMEOUT));
                        crate::mcp_http::write_reply(
                            &mut s,
                            (
                                "503 Service Unavailable",
                                vec![],
                                "text/plain; charset=utf-8",
                                "too many active HTTP connections".into(),
                            ),
                        );
                    }
                    continue;
                };
                let _ = s.set_read_timeout(Some(HTTP_READ_TIMEOUT));
                let _ = s.set_write_timeout(Some(HTTP_READ_TIMEOUT));
                let k = kernel.clone();
                let sess = sessions.clone();
                let db = db_path.clone();
                let ont = ontology.clone();
                let rl = rate_limit.clone();
                let auth = auth.clone();
                let admin = admin.clone();
                let tls = tls.clone();
                let mcp = mcp.clone();
                let stream_slots = active_streams.clone();
                // AG-52: the peer for the login per-IP layer (before the
                // TLS wrap consumes the stream).
                let peer_ip = s
                    .peer_addr()
                    .map(|a| a.ip())
                    .unwrap_or(IpAddr::from([0, 0, 0, 0]));
                std::thread::spawn(move || {
                    let mut permit = Some(permit);
                    match tls {
                        None => handle_http(
                            &mut s,
                            peer_ip,
                            &k,
                            &sess,
                            &db,
                            &ont,
                            &rl,
                            &auth,
                            admin.as_deref(),
                            mcp.as_deref(),
                            Some((&mut permit, &stream_slots)),
                        ),
                        Some(cfg) => {
                            let Some(mut t) = https_accept(s, cfg) else {
                                return;
                            };
                            handle_http(
                                &mut t,
                                peer_ip,
                                &k,
                                &sess,
                                &db,
                                &ont,
                                &rl,
                                &auth,
                                admin.as_deref(),
                                mcp.as_deref(),
                                Some((&mut permit, &stream_slots)),
                            );
                            t.conn.send_close_notify();
                            let _ = t.flush();
                        }
                    }
                });
            }
            Err(e) => {
                // ponytail: don't die on transient accept errors.
                if cfg!(debug_assertions) {
                    eprintln!("metrics accept error: {}", e);
                }
            }
        }
    }
}

/// The TLS handshake for one HTTPS connection, bounded so a silent peer
/// cannot hold the thread; `None` (logged in debug) when it fails.
fn https_accept(
    s: TcpStream,
    cfg: Arc<rustls::ServerConfig>,
) -> Option<rustls::StreamOwned<rustls::ServerConnection, TcpStream>> {
    let mut conn = rustls::ServerConnection::new(cfg).ok()?;
    let mut s = s;
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let handshake_started = Instant::now();
    while conn.is_handshaking() {
        if handshake_started.elapsed() >= HTTP_REQUEST_DEADLINE {
            return None;
        }
        if let Err(e) = conn.complete_io(&mut s) {
            if cfg!(debug_assertions) {
                eprintln!("https handshake: {e}");
            }
            return None;
        }
    }
    let _ = s.set_read_timeout(Some(HTTP_READ_TIMEOUT));
    Some(rustls::StreamOwned::new(conn, s))
}

/// Build graph JSON: { nodes: [...], edges: [...] }.
/// Query params: ?koid=<hex> to center on a node (direct point read + immediate outbound neighbors), &detail=1 for properties.
/// Without koid, returns a paginated slice of heads (`?limit=200&offset=0`, clamped 1..=2000) + their outbound relationships, plus `total`/`offset`/`limit`/`truncated`.
pub(crate) fn graph_api(k: &Kernel, path: &str, subject: &Subject) -> Result<String, String> {
    let mut center_koid: Option<KOID> = None;
    let mut detail = false;
    let mut type_filter: Option<String> = None;
    // `?document=<koid>&kind=entity&offset=0&limit=200`: one saved document's objects, paged
    let (mut document, mut doc_kind, mut doc_offset, mut doc_limit): (
        Option<String>,
        String,
        usize,
        usize,
    ) = (None, "entity".into(), 0, 200);

    // Parse query string (ponytail: manual parsing, no url crate dep).
    if let Some(qs) = path.split_once('?').map(|(_, q)| q) {
        for pair in qs.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "koid" => {
                        center_koid =
                            Some(KOID::from_hex(v).map_err(|e| format!("bad koid: {}", e))?);
                    }
                    "detail" => {
                        detail = v == "1" || v == "true";
                    }
                    "document" => document = Some(url_decode(v)),
                    "kind" => doc_kind = url_decode(v),
                    "offset" => doc_offset = v.parse().unwrap_or(0),
                    "limit" => doc_limit = v.parse().unwrap_or(200),
                    "type" => {
                        type_filter = Some(url_decode(v));
                    }
                    _ => {}
                }
            }
        }
    }

    // P3-M1 (auth006): the caller's session subject — never a hardcoded
    // admin. The tenant claim confines every kernel read/write.
    let browser_ctx = KnowledgeContext::from(subject.clone());
    // The filter applies to document views as well as ordinary graph walks.
    let tenant_filter: Option<String> = path.split_once('?').and_then(|(_, qs)| {
        qs.split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == "tenant")
            .map(|(_, v)| url_decode(v))
    });
    if let Some(doc) = &document {
        return crate::tools::doc_graph::document_graph(
            k,
            subject,
            doc,
            tenant_filter.as_deref(),
            &doc_kind,
            doc_offset,
            doc_limit,
        );
    }

    let mut nodes: Vec<J> = Vec::new();
    let mut edges: Vec<J> = Vec::new();
    let mut nodes_added: HashSet<String> = HashSet::new(); // to avoid duplicate nodes
    let mut edges_done: HashSet<(String, String)> = HashSet::new(); // to avoid duplicate edges
    let mut edge_counts: HashMap<String, usize> = HashMap::new();
    let mut hidden_document_objects = 0usize;
    let total_heads: usize;
    let truncated: bool;
    let applied_limit: usize;

    // When a specific KOID is requested (e.g. Inspector detail view), do a direct
    // point read + immediate neighbor traversal instead of scanning and returning
    // the entire database.
    let start_koids: Vec<KOID> = if let Some(c) = center_koid {
        applied_limit = 1;
        let mut v = Vec::new();
        if let Ok(ko) = k.get(browser_ctx.clone(), &c) {
            if ko.lifecycle.state != LifecycleState::Deleted
                && tenant_filter
                    .as_ref()
                    .is_none_or(|tf| ko.metadata.tenant.as_deref() == Some(tf.as_str()))
            {
                add_node_api(&mut nodes, &mut nodes_added, &ko, detail);
                v.push(c);
            }
        }
        total_heads = v.len();
        truncated = false;
        v
    } else {
        let heads = k.scan_heads().map_err(|e| format!("scan: {}", e))?;
        let mut head_koids: Vec<KOID> = Vec::new();
        for (koid, _ver, _ts, state) in &heads {
            if *state == LifecycleState::Deleted {
                continue;
            }
            let ko = match k.get(browser_ctx.clone(), koid) {
                Ok(ko) => ko,
                Err(_) => continue,
            };
            if let Some(ref tf) = tenant_filter {
                if ko.metadata.tenant.as_deref() != Some(tf.as_str()) {
                    continue;
                }
            }
            // saved document objects are drawn per document (`?document=`), never all at once here
            if type_filter.is_none()
                && crate::tools::doc_graph::DOC_TYPES.contains(&ko.metadata.type_name.as_str())
            {
                hidden_document_objects += 1;
                continue;
            }
            if let Some(ref tf) = type_filter {
                if ko.metadata.type_name != *tf {
                    continue;
                }
            }
            head_koids.push(*koid);
        }
        total_heads = head_koids.len();
        applied_limit = doc_limit.clamp(1, 2000);
        let page: Vec<KOID> = head_koids
            .into_iter()
            .skip(doc_offset)
            .take(applied_limit)
            .collect();
        truncated = doc_offset.saturating_add(page.len()) < total_heads;
        page
    };

    // Phase 1: add all starting nodes (respecting tenant filter).
    for koid in &start_koids {
        let hex = koid.to_hex();
        if nodes_added.contains(&hex) {
            continue;
        }
        if let Ok(ko) = k.get(browser_ctx.clone(), koid) {
            add_node_api(&mut nodes, &mut nodes_added, &ko, detail);
        }
    }

    // Phase 2: traverse edges from EVERY starting node.
    for koid in &start_koids {
        traverse_edges(
            k,
            koid,
            &mut nodes,
            &mut nodes_added,
            &mut edges,
            &mut edges_done,
            detail,
            &browser_ctx,
            &mut edge_counts,
        );
    }

    // Apply edge counts to node sizes (hub nodes are bigger).
    for node in &mut nodes {
        let koid = node["koid"].as_str().unwrap_or("");
        let count = edge_counts.get(koid).copied().unwrap_or(0);
        // Size: base 18 + 4 per edge (max 42).
        let size = (18 + count * 4).min(42);
        node["size"] = json!(size);
        node["edge_count"] = json!(count);
    }

    // A detail view says what a policy hides from this reader: the policy's
    // names (or the only names left), never which of them the object holds.
    if detail {
        for node in nodes.iter_mut().filter(|n| n.get("properties").is_some()) {
            let tenant = node["tenant"].as_str().filter(|t| !t.is_empty());
            let ty = node["type_name"].as_str().unwrap_or("");
            let Ok(mask) = k.property_mask(subject, tenant, ty) else {
                continue;
            };
            if mask.is_empty() {
                continue;
            }
            let mut marker = json!({});
            if !mask.hidden.is_empty() {
                marker["names"] = json!(mask.hidden);
            }
            if let Some(only) = &mask.only {
                marker["all_but"] = json!(only);
            }
            node["hidden_by_policy"] = marker;
        }
    }

    // Collect available tenants for the filter dropdown.
    let mut tenants: Vec<String> = nodes
        .iter()
        .filter_map(|n| n["tenant"].as_str())
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    tenants.sort();

    Ok(json!({
        "nodes": nodes,
        "edges": edges,
        "tenants": tenants,
        "tenant_filter": tenant_filter,
        "hidden": {"document_objects": hidden_document_objects},
        "total": total_heads,
        "offset": if center_koid.is_some() { 0 } else { doc_offset },
        "limit": applied_limit,
        "truncated": truncated,
    })
    .to_string())
}

pub(crate) fn add_node_api(
    nodes: &mut Vec<J>,
    nodes_added: &mut HashSet<String>,
    ko: &KnowledgeObject,
    detail: bool,
) {
    let hex = ko.koid.to_hex();
    if nodes_added.contains(&hex) {
        return;
    }
    nodes_added.insert(hex.clone());
    let c = color_for_type(&ko.metadata.type_name);
    let label = node_label(ko, 30);
    // justified: KO without tenant → empty tenant label
    let tenant = ko.metadata.tenant.clone().unwrap_or_default();
    let key_props: Vec<J> = ko
        .properties
        .iter()
        .take(3)
        .map(|(k, v)| json!({"key": k, "value": value_to_json(v)}))
        .collect();
    let mut node = json!({
        "koid": hex,
        "type_name": ko.metadata.type_name,
        "tenant": tenant,
        "label": label,
        "color": c,
        "version": ko.version,
        "key_props": key_props,
    });
    if detail {
        let props: serde_json::Map<String, J> = ko
            .properties
            .iter()
            .map(|(k, v)| (k.clone(), value_to_json(v)))
            .collect();
        node["properties"] = json!(props);
        node["lifecycle"] = json!({
            "state": ko.lifecycle.state.to_string(),
            "origin": format!("{:?}", ko.lifecycle.origin),
        });
        node["tags"] = json!(ko.metadata.tags);
        node["schema_version"] = json!(ko.metadata.schema_version);
        node["security"] = json!({
            "owner": ko.security.owner,
            "classification": ko.security.classification,
            "acl_count": ko.security.acl.len(),
        });
        if let Some(ref sem) = ko.semantic {
            node["semantic"] = json!({
                "embedding_model": sem.embedding_model,
                "embedding_dims": sem.embedding.as_ref().map(|v| v.len()).unwrap_or(0),
                "confidence": sem.confidence,
                "summary": sem.summary,
            });
        }
        node["extensions"] = json!(ko
            .extensions
            .iter()
            .map(|(k, v)| (k.clone(), value_to_json(v)))
            .collect::<serde_json::Map<_, _>>());
        node["relationships"] = json!(ko
            .relationships
            .iter()
            .map(|r| json!({
                "target": r.target.to_hex(),
                "type": r.rel_type,
                "direction": format!("{:?}", r.direction),
            }))
            .collect::<Vec<_>>());
        node["event_refs"] = json!(ko.event_refs.len());
    }
    nodes.push(node);
}

/// Traverse outbound relationships from a node, adding edges and discovering new nodes.
/// Separate from node addition so every head gets edge-traversed, even nodes discovered
/// via another node's edges.
pub(crate) fn traverse_edges(
    k: &Kernel,
    koid: &KOID,
    nodes: &mut Vec<J>,
    nodes_added: &mut HashSet<String>,
    edges: &mut Vec<J>,
    edges_done: &mut HashSet<(String, String)>,
    detail: bool,
    ctx: &KnowledgeContext,
    edge_counts: &mut HashMap<String, usize>,
) {
    let q = TraverseQuery {
        context: ctx.clone(),
        start: *koid,
        rel_type: None,
        depth: 1,
        direction: Some(Direction::Outbound),
    };
    let hits = match k.traverse(q) {
        Ok(h) => h,
        Err(_) => return,
    };
    let source_hex = koid.to_hex();
    for h in &hits {
        let target_hex = h.koid.to_hex();
        // Skip duplicate edges.
        let edge_key = (source_hex.clone(), target_hex.clone());
        if edges_done.contains(&edge_key) {
            continue;
        }
        edges_done.insert(edge_key);
        edges.push(json!({
            "source": source_hex,
            "target": target_hex,
            "rel_type": h.rel_type,
        }));
        *edge_counts.entry(source_hex.clone()).or_insert(0) += 1;
        *edge_counts.entry(target_hex.clone()).or_insert(0) += 1;
        // Discover target node if not already added.
        if !nodes_added.contains(&target_hex) {
            if let Ok(ko) = k.get(ctx.clone(), &h.koid) {
                add_node_api(nodes, nodes_added, &ko, detail);
            }
        }
    }
}

/// Build a human-readable label for a knowledge object.
/// Priority: "name" property → "title" → first text property → type_name → KOID prefix.
pub(crate) fn node_label(ko: &KnowledgeObject, max_len: usize) -> String {
    // Try named properties first.
    for key in &["name", "title", "label", "subject", "id"] {
        if let Some(v) = ko.properties.get(*key) {
            let s = value_to_string(v);
            if !s.is_empty() {
                return truncate(&s, max_len);
            }
        }
    }
    // First text property
    for v in ko.properties.values() {
        if let Value::Text(s) = v {
            if !s.is_empty() {
                return truncate(s, max_len);
            }
        }
    }
    // Fallback: type_name
    truncate(&ko.metadata.type_name, max_len)
}

pub(crate) fn value_to_string(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        Value::Bytes(_) => "(binary)".into(),
        Value::List(items) => format!("[{} items]", items.len()),
        Value::Map(m) => format!("{{{} keys}}", m.len()),
    }
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut end = max.saturating_sub(3).min(s.len());
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

pub(crate) fn color_for_type(type_name: &str) -> &str {
    const COLORS: &[&str] = &[
        "#8be9fd", "#ff79c6", "#50fa7b", "#ffb86c", "#bd93f9", "#ff5555", "#f1fa8c", "#6be5c1",
        "#ff92d0", "#a6e3a1", "#89b4fa", "#fab387", "#cba6f7", "#f38ba8", "#94e2d5", "#74c7ec",
    ];
    let mut h: u32 = 0;
    for b in type_name.as_bytes() {
        h = h.wrapping_mul(31).wrapping_add(*b as u32);
    }
    COLORS[(h as usize) % COLORS.len()]
}

// ---------------------------------------------------------------------------
// HTTP auth helpers
// ---------------------------------------------------------------------------

pub(crate) fn extract_token(path: &str, req: &str) -> Option<String> {
    // From query param: ?token=abc123
    if let Some(token) = query_token(path) {
        return Some(token);
    }
    // From Authorization header: Bearer abc123 (name and scheme are
    // case-insensitive, RFC 9110 — browsers and proxies vary the casing)
    for line in req.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        let value = value.trim();
        if value.len() > 7 && value[..7].eq_ignore_ascii_case("bearer ") {
            return Some(value[7..].trim().to_string());
        }
    }
    session_cookie(req)
}

fn query_token(path: &str) -> Option<String> {
    path.split_once('?')
        .map(|(_, q)| q)?
        .split('&')
        .find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == "token").then(|| value.to_string())
        })
}

/// Largest `POST /api/v1/documents` body (base64 JSON, so ~48 MiB of file).
const MAX_DOCUMENT_BODY: usize = 64 * 1024 * 1024;

const SESSION_COOKIE: &str = "aikoql_session";

/// The Studio session cookie value, if the request carries one.
fn session_cookie(req: &str) -> Option<String> {
    req.lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(n, _)| n.eq_ignore_ascii_case("cookie"))
        .flat_map(|(_, v)| v.split(';'))
        .find_map(|pair| {
            let (k, v) = pair.trim().split_once('=')?;
            (k == SESSION_COOKIE && !v.is_empty()).then(|| v.to_string())
        })
}

fn has_header(req: &str, name: &str) -> bool {
    req.lines()
        .filter_map(|l| l.split_once(':'))
        .any(|(n, _)| n.eq_ignore_ascii_case(name))
}

/// CSRF guard: a write whose only credential is the ambient session cookie
/// must carry the custom `X-Aikoql-Csrf` header. A cross-site page cannot
/// add a custom header without a CORS preflight (which this server answers
/// without credentials support), and SameSite=Strict already withholds the
/// cookie from cross-site requests; this is the second layer.
fn cookie_write_without_csrf(method: &str, path: &str, req: &str) -> bool {
    !matches!(method, "GET" | "HEAD" | "OPTIONS")
        // login is credential-based and ignores any cookie: a stale one must
        // not lock the sign-in form out
        && path.split('?').next() != Some("/api/login")
        && query_token(path).is_none()
        && !has_header(req, "authorization")
        && session_cookie(req).is_some()
        && !has_header(req, "x-aikoql-csrf")
}

/// `Set-Cookie` for a session (`ttl` seconds) or, with `ttl` 0, its removal.
/// `Secure` only behind a TLS-terminating proxy that says so.
fn session_cookie_header(token: &str, ttl: u64, req: &str) -> String {
    let secure = req.lines().filter_map(|l| l.split_once(':')).any(|(n, v)| {
        n.eq_ignore_ascii_case("x-forwarded-proto") && v.trim().eq_ignore_ascii_case("https")
    });
    format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={ttl}{}",
        if secure { "; Secure" } else { "" }
    )
}

/// P3-M1 (§53): HTTP login credentials. Users come from [auth].users with
/// argon2id hashes (`aikoql hash-password`); with no configured users,
/// AIKOQL_ADMIN_PASSWORD bootstraps a single admin at serve start. Neither
/// present → is_configured() is false and every login fails (fail-closed,
/// no hardcoded credentials anywhere).
pub(crate) struct AuthResolver {
    users: Vec<crate::config::AuthUser>,
    /// The AIKOQL_ADMIN_PASSWORD bootstrap, kept apart from `users`: it arms
    /// is_configured() (and so the OAuth surface), but enterprise break-glass
    /// consults config users only — the env password just seeds the store.
    admin: Option<crate::config::AuthUser>,
    ttl_secs: u64,
    /// per configured login: (consecutive failures, locked until unix ms)
    fails: Mutex<HashMap<String, (u32, i64)>>,
    /// AG-52: per source-IP failures, same doubling shape — a username
    /// spray can't dodge the per-login backoff. In-memory only (a restart
    /// resets it; the per-login state persists).
    ips: Mutex<HashMap<IpAddr, (u32, i64)>>,
    /// AG-52: X-Forwarded-For is trusted only from this peer.
    trusted_proxy: Option<IpAddr>,
    /// AG-52: the login-backoff state file (survives restarts). None = the
    /// in-memory behavior (tests, embedded use).
    state_path: Option<PathBuf>,
}

/// Wrong passwords a login gets before the backoff starts.
const FREE_FAILS: u32 = 5;
/// Wrong passwords one address gets before ITS backoff starts (an address
/// is shared — NAT — so the free allowance is wider).
pub(crate) const FREE_IP_FAILS: u32 = 20;
/// The longest backoff, in seconds.
const MAX_BACKOFF_SECS: u64 = 900;

/// The doubling backoff the login and per-IP layers share: failure n
/// (1-based, past the free allowance) waits 2^(n-free) s, capped.
fn backoff_secs(n: u32, free: u32) -> u64 {
    1u64.checked_shl(n.saturating_sub(free))
        .unwrap_or(u64::MAX)
        .min(MAX_BACKOFF_SECS)
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl AuthResolver {
    /// Test-only convenience (AG-52's `with_state` is the serve path);
    /// cfg(test) so the bin build does not flag it dead
    #[cfg(test)]
    pub(crate) fn new(
        users: Vec<crate::config::AuthUser>,
        admin_password: Option<&str>,
        ttl_secs: u64,
    ) -> Self {
        Self::with_state(users, admin_password, ttl_secs, None)
    }

    /// AG-52: `state_path` persists the fail map next to the database, so a
    /// serve restart keeps its login backoffs; None keeps the in-memory
    /// behavior.
    pub(crate) fn with_state(
        users: Vec<crate::config::AuthUser>,
        admin_password: Option<&str>,
        ttl_secs: u64,
        state_path: Option<PathBuf>,
    ) -> Self {
        let admin = admin_password
            .filter(|_| !users.iter().any(|u| u.username == "admin"))
            .and_then(|pw| {
                use argon2::password_hash::PasswordHasher;
                let salt = argon2::password_hash::SaltString::generate(
                    &mut argon2::password_hash::rand_core::OsRng,
                );
                match argon2::Argon2::default().hash_password(pw.as_bytes(), &salt) {
                    Ok(h) => Some(crate::config::AuthUser {
                        username: "admin".into(),
                        hash: h.to_string(),
                        roles: vec!["admin".into()],
                    }),
                    Err(e) => {
                        eprintln!("admin password hash failed: {e}");
                        None
                    }
                }
            });
        // AG-52: reload the persisted fail state; a torn or unreadable file
        // reads as no state (the backoff restarts — fail open, login never
        // blocked by a corrupted sidecar).
        let fails = state_path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<HashMap<String, (u32, i64)>>(&s).ok())
            .unwrap_or_default();
        AuthResolver {
            users,
            admin,
            ttl_secs,
            fails: Mutex::new(fails),
            ips: Mutex::new(HashMap::new()),
            trusted_proxy: None,
            state_path,
        }
    }

    /// AG-52: arm the proxy trust — set once at serve start, before the
    /// resolver is shared.
    pub(crate) fn set_trusted_proxy(&mut self, proxy: Option<IpAddr>) {
        self.trusted_proxy = proxy;
    }

    pub(crate) fn is_configured(&self) -> bool {
        !self.users.is_empty() || self.admin.is_some()
    }

    pub(crate) fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    /// argon2id-verify `password` against the configured hash for
    /// `username`; the user's roles on match.
    /// A configured login's current roles (None: no such login) — what an
    /// OAuth grant carries at each check, so removing a login revokes it.
    pub(crate) fn roles_of(&self, username: &str) -> Option<Vec<String>> {
        self.users
            .iter()
            .find(|u| u.username == username)
            .or(self.admin.as_ref().filter(|a| a.username == username))
            .map(|u| u.roles.clone())
    }

    /// AG-52: the fail state as JSON (only live locks, so the file stays
    /// small), written atomically — a crash mid-write keeps the last state.
    fn save(&self) {
        let Some(path) = &self.state_path else { return };
        // justified: Mutex poison is unrecoverable
        let fails = self.fails.lock().unwrap();
        let now = unix_ms();
        let live: HashMap<&String, &(u32, i64)> = fails
            .iter()
            .filter(|(_, (_, until))| *until > now)
            .collect();
        let Ok(json) = serde_json::to_string(&live) else {
            return;
        };
        let tmp = path.with_extension("login-backoff.tmp");
        if std::fs::write(&tmp, json).is_err() {
            return;
        }
        let _ = std::fs::rename(&tmp, path);
    }

    /// Seconds `username` must wait before its next sign-in attempt.
    pub(crate) fn locked_for(&self, username: &str) -> Option<u64> {
        // justified: Mutex poison is unrecoverable
        let fails = self.fails.lock().unwrap();
        let left = fails.get(username)?.1 - unix_ms();
        (left > 0).then_some((left as u64).div_ceil(1000))
    }

    /// Refused while `username` is backing off (locked_for); a wrong
    /// password extends the backoff, a right one clears it.
    pub(crate) fn verify(&self, username: &str, password: &str) -> Option<Vec<String>> {
        use argon2::password_hash::PasswordVerifier;
        let u = self
            .users
            .iter()
            .find(|u| u.username == username)
            .or(self.admin.as_ref().filter(|a| a.username == username))?;
        if self.locked_for(username).is_some() {
            return None;
        }
        let ok = argon2::PasswordHash::new(&u.hash).is_ok_and(|parsed| {
            argon2::Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        });
        // justified: Mutex poison is unrecoverable
        let mut fails = self.fails.lock().unwrap();
        if ok {
            fails.remove(username);
            drop(fails);
            self.save();
            return Some(u.roles.clone());
        }
        let (n, until) = fails.entry(username.to_string()).or_insert((0, unix_ms()));
        *n += 1;
        if *n >= FREE_FAILS {
            *until = unix_ms() + (backoff_secs(*n, FREE_FAILS) * 1000) as i64;
        }
        drop(fails);
        self.save();
        None
    }

    /// argon2id-verify against the CONFIG-FILE users only. Enterprise
    /// break-glass falls back here after the store hash: a config-file admin
    /// keeps its v0.4.0 password, while the env bootstrap entry is never
    /// consulted (in enterprise the env only seeds the user store). Honors
    /// the per-login backoff; the caller counts refusals at the IP layer.
    pub(crate) fn verify_config(&self, username: &str, password: &str) -> Option<Vec<String>> {
        use argon2::password_hash::PasswordVerifier;
        let u = self.users.iter().find(|u| u.username == username)?;
        if self.locked_for(username).is_some() {
            return None;
        }
        let ok = argon2::PasswordHash::new(&u.hash).is_ok_and(|parsed| {
            argon2::Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        });
        ok.then(|| u.roles.clone())
    }

    /// AG-52: seconds `ip` must wait before its next login attempt.
    pub(crate) fn ip_wait(&self, ip: IpAddr) -> Option<u64> {
        // justified: Mutex poison is unrecoverable
        let ips = self.ips.lock().unwrap();
        let left = ips.get(&ip)?.1 - unix_ms();
        (left > 0).then_some((left as u64).div_ceil(1000))
    }

    /// AG-52: record a failed login attempt from `ip` (callers count every
    /// refusal — unknown usernames included).
    pub(crate) fn ip_failure(&self, ip: IpAddr) {
        // justified: Mutex poison is unrecoverable
        let mut ips = self.ips.lock().unwrap();
        let (n, until) = ips.entry(ip).or_insert((0, unix_ms()));
        *n += 1;
        if *n >= FREE_IP_FAILS {
            *until = unix_ms() + (backoff_secs(*n, FREE_IP_FAILS) * 1000) as i64;
        }
    }

    /// AG-52: the client address for login-rate purposes — the peer,
    /// except when the peer is the configured trusted proxy, in which case
    /// the last X-Forwarded-For hop (the one the proxy appended) is the
    /// client. An unparseable entry falls back to the peer.
    pub(crate) fn client_ip(&self, peer: IpAddr, headers: &str) -> IpAddr {
        let Some(proxy) = self.trusted_proxy else {
            return peer;
        };
        if peer != proxy {
            return peer;
        }
        for line in headers.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case("x-forwarded-for") {
                if let Some(last) = value.split(',').next_back().map(str::trim) {
                    if let Ok(ip) = last.parse() {
                        return ip;
                    }
                }
                break;
            }
        }
        peer
    }
}

pub(crate) fn handle_login(
    body: &str,
    sessions: &Mutex<HashMap<String, HttpSession>>,
    auth: &AuthResolver,
    client_ip: IpAddr,
) -> Result<String, (&'static str, String)> {
    let unauthorized = |e: String| ("401 Unauthorized", e);
    let creds: J =
        serde_json::from_str(body).map_err(|e| unauthorized(format!("bad JSON: {}", e)))?;
    let username = creds.get("username").and_then(|v| v.as_str()).unwrap_or("");
    let password = creds.get("password").and_then(|v| v.as_str()).unwrap_or("");

    if let Some(wait) = auth.locked_for(username) {
        return Err((
            "429 Too Many Requests",
            format!("too many failed sign-ins; retry in {wait} s"),
        ));
    }
    // AG-52: the per-IP layer sits in front of the credential check, so a
    // spray across usernames is refused before argon2 even runs.
    if let Some(wait) = auth.ip_wait(client_ip) {
        return Err((
            "429 Too Many Requests",
            format!("too many failed sign-ins from your address; retry in {wait} s"),
        ));
    }
    // Enterprise break-glass (Task 5): with multi-user on, the bootstrap
    // admin verifies against the user store's hash — AIKOQL_ADMIN_PASSWORD only
    // seeded it. Config-file users keep the AuthResolver path untouched.
    let roles = match crate::session::users() {
        Some(store) if username == crate::users::ADMIN_SUB => store
            .lock()
            .unwrap() // justified: Mutex poison is unrecoverable
            .verify_admin_password(password)
            .unwrap_or(false)
            .then(|| vec!["admin".to_string()])
            // a config-file admin ([auth].users) keeps its v0.4.0 password;
            // the env bootstrap entry is not consulted (it only seeds)
            .or_else(|| auth.verify_config(username, password)),
        _ => auth.verify(username, password),
    }
    .ok_or_else(|| {
        auth.ip_failure(client_ip);
        unauthorized("invalid credentials".into())
    })?;
    let token = mint_session(sessions, username, roles, auth.ttl_secs()).map_err(unauthorized)?;
    Ok(token)
}

/// Mint a 256-bit CSPRNG session token (64 hex chars — P3-M1 auth002) and
/// store the session.
fn mint_session(
    sessions: &Mutex<HashMap<String, HttpSession>>,
    username: &str,
    roles: Vec<String>,
    ttl_secs: u64,
) -> Result<String, String> {
    mint_scoped_session(sessions, username, roles, ttl_secs, None)
}

fn mint_scoped_session(
    sessions: &Mutex<HashMap<String, HttpSession>>,
    username: &str,
    roles: Vec<String>,
    ttl_secs: u64,
    cloud_tenant: Option<String>,
) -> Result<String, String> {
    let mut raw = [0u8; 32];
    getrandom::getrandom(&mut raw).map_err(|e| format!("session token: {e}"))?;
    let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    // justified: Mutex poison is unrecoverable
    let mut records = sessions.lock().unwrap();
    if cloud_tenant.is_some() {
        records.retain(|_, session| session.created.elapsed().as_secs() < session.ttl_secs);
        if records.len() >= 4096 {
            return Err("Studio session capacity reached".into());
        }
    }
    records.insert(
        token.clone(),
        HttpSession {
            username: username.to_string(),
            roles,
            cloud_tenant,
            created: Instant::now(),
            ttl_secs,
        },
    );
    Ok(token)
}

pub(crate) fn validate_token(
    token: Option<&str>,
    sessions: &Mutex<HashMap<String, HttpSession>>,
) -> Option<Subject> {
    let token = token?;
    // justified: Mutex poison is unrecoverable
    let guard = sessions.lock().unwrap();
    let sess = guard.get(token)?;
    // P3-M1 (auth003): the session's configured TTL ([auth].session_ttl_seconds,
    // default 24h). TTL 0 = login disabled-by-expiry.
    if sess.created.elapsed().as_secs() >= sess.ttl_secs {
        return None;
    }
    let mut subject = Subject::scoped(
        sess.username.clone(),
        sess.roles.clone(),
        sess.cloud_tenant.clone(),
    );
    if sess.cloud_tenant.is_some() {
        return Some(subject);
    }
    // Enterprise (Task 5): the store's roles are authoritative, per request
    // — a revocation takes effect on the next call. Users not in the store
    // (config-file logins) keep their session snapshot.
    if let Some(store) = crate::session::users() {
        // justified: Mutex poison is unrecoverable
        if let Ok(Some(roles)) = store.lock().unwrap().roles_of(&sess.username) {
            subject.roles = roles;
        }
    }
    Some(subject)
}

/// Fabric assertions carry live roles and a server-checked tenant. A deleted enterprise user or
/// failed store read must never fall back to the roles minted into an old Studio cookie.
fn fabric_subject(
    token: Option<&str>,
    req: &str,
    sessions: &Mutex<HashMap<String, HttpSession>>,
    auth: &AuthResolver,
) -> Result<Subject, (&'static str, &'static str)> {
    let mut subject =
        validate_token(token, sessions).ok_or(("401 Unauthorized", "login required"))?;
    let selections: Vec<&str> = req
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("x-aikoql-tenant")
                .then_some(value.trim())
        })
        .collect();
    if selections.len() > 1 || selections.first().is_some_and(|s| s.is_empty()) {
        return Err(("400 Bad Request", "select one valid tenant"));
    }
    if let Some(tenant) = &subject.tenant {
        if selections
            .first()
            .is_some_and(|selected| *selected != tenant.as_str())
        {
            return Err(("403 Forbidden", "tenant is not assigned to this user"));
        }
        return Ok(subject);
    }
    let mut grants = Vec::new();
    let mut community = true;
    if let Some(store) = crate::session::users() {
        let guard = store
            .lock()
            .map_err(|_| ("503 Service Unavailable", "user directory unavailable"))?;
        match (
            guard.roles_of(&subject.name),
            guard.tenants_of(&subject.name),
        ) {
            (Ok(Some(roles)), Ok(Some(tenants))) => {
                subject.roles = roles;
                grants = tenants;
                community = false;
            }
            (Ok(None), Ok(None)) => {
                subject.roles = auth
                    .roles_of(&subject.name)
                    .ok_or(("401 Unauthorized", "login revoked"))?;
            }
            _ => return Err(("503 Service Unavailable", "user directory unavailable")),
        }
    }
    let configured = std::env::var("AIKOQL_FABRIC_TENANT").ok();
    let is_admin = subject.roles.iter().any(|r| r == "admin");
    let default = (community || is_admin).then(|| configured.as_deref().unwrap_or("local"));
    subject.tenant = Some(
        crate::fabric::select_org(selections.first().copied(), is_admin, &grants, default)
            .map_err(|_| ("403 Forbidden", "tenant is not assigned to this user"))?,
    );
    Ok(subject)
}

/// Task 6: the session's live roles for the REST gate — the user store is
/// authoritative when open (a revocation takes effect on the next call),
/// exactly as validate_token resolves them, but WITHOUT the TTL check: the
/// gate must never change a session's community-mode TTL behavior.
pub(crate) fn live_roles(
    token: Option<&str>,
    sessions: &Mutex<HashMap<String, HttpSession>>,
) -> Option<Vec<String>> {
    let token = token?;
    // justified: Mutex poison is unrecoverable
    let guard = sessions.lock().unwrap();
    let sess = guard.get(token)?;
    let mut roles = sess.roles.clone();
    if sess.cloud_tenant.is_some() {
        return Some(roles);
    }
    if let Some(store) = crate::session::users() {
        // justified: Mutex poison is unrecoverable
        if let Ok(Some(store_roles)) = store.lock().unwrap().roles_of(&sess.username) {
            roles = store_roles;
        }
    }
    Some(roles)
}

pub(crate) fn aikoql_endpoint(
    k: &Kernel,
    query: &str,
    subject: &Subject,
    tenant: Option<&str>,
    ontology: &OntologyRegistry,
    mode: crate::semantic_query::Mode,
) -> Result<String, String> {
    if query.trim().is_empty() {
        return Err("empty query".into());
    }
    // Parse the aikoql statement.
    let stmt = aikoql_compiler::parser::parse(query).map_err(|e| e.to_string())?;

    // CREATE mutation.
    if let aikoql_compiler::parser::ast::Statement::Create(create) = &stmt {
        if !subject.roles.contains(&"admin".to_string()) {
            return Err("CREATE requires admin role".into());
        }
        let mut props = PropertyMap::new();
        for (k, v) in &create.properties {
            props.insert(k.clone(), compiler_expr_to_value(v));
        }
        let r = k
            .remember(RememberRequest {
                context: subject.clone().into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: create.entity.clone(),
                    tenant: tenant.map(String::from),
                    schema_version: 1,
                    tags: vec![],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                security: None,
                extensions: ExtensionMap::new(),
                origin: Origin::Human,
                note: None,
                referential_policy: ReferentialPolicy::default(),
            })
            .map_err(|e| e.to_string())?;
        return Ok(
            json!({"created": r.koid.to_hex(), "version": r.version, "commit_ts": commit_ts_millis(r.commit_ts)})
                .to_string(),
        );
    }

    // Query: MATCH, TRAVERSE, etc. — compiled against the caller's tenant's ontology (R9: the
    // plan carries the caller's roles and tenant), answered in canonical names unless raw.
    let compiled = crate::semantic_query::compile(query, subject, tenant, ontology)?;
    let masked_before = aikoql_kernel::masked_on_this_thread();
    let answer = crate::semantic_query::run(
        k,
        &compiled,
        mode,
        crate::semantic_query::Shape {
            extensions: false,
            per_row_provenance: false,
        },
        tenant,
    )?;
    if answer.rows.is_empty() {
        crate::semantic_query::check_known(k, &compiled, subject)?;
    }
    let mut out = answer.to_json();
    // how many objects the answer read with properties hidden by policy (counted per object of
    // a type the reader's rules cover, never by what it holds): Studio marks the answer partial
    let masked = aikoql_kernel::masked_on_this_thread() - masked_before;
    if masked > 0 {
        out["masked"] = json!(masked);
    }
    Ok(out.to_string())
}

pub(crate) fn parse_query_param(path: &str, key: &str) -> String {
    path.split_once('?')
        .and_then(|(_, qs)| {
            qs.split('&')
                .filter_map(|p| p.split_once('='))
                .find(|(k, _)| *k == key)
                .map(|(_, v)| url_decode(v))
        })
        // justified: missing query param → empty value
        .unwrap_or_default()
}

/// Percent-decoding over bytes ('+' is a space), then UTF-8 (lossy):
/// a multi-byte character decodes whole, an escape at the very end
/// decodes, and an invalid escape is kept as written. The hex digits are
/// read as bytes — a str slice there could split a character and panic.
/// The console's older read routes, which take their tenant from the query string.
fn legacy_read(route: &str) -> bool {
    ["/api/graph", "/api/schema", "/api/explain", "/api/aikoql"]
        .iter()
        .any(|p| route.starts_with(p))
}

pub(crate) fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                match (hex(b[i + 1]), hex(b[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                        continue;
                    }
                    _ => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Schema discovery — critical for agent schema-awareness
// ---------------------------------------------------------------------------

/// The types, their property names, object counts and tenants, as far as `subject` may read
/// them: an unscoped admin sees everything; anyone else only what the kernel lets them read.
pub(crate) fn schema_endpoint(k: &Kernel, subject: &Subject) -> Result<String, String> {
    let heads = k.scan_heads().map_err(|e| format!("{}", e))?;
    let mut schema: serde_json::Map<String, J> = serde_json::Map::new();

    // Aggregate property keys per type by scanning live objects.
    let ctx = KnowledgeContext::from(subject.clone());
    let mut type_props: HashMap<String, HashSet<String>> = HashMap::new();
    let mut type_counts: HashMap<String, usize> = HashMap::new();
    let mut type_tenants: HashMap<String, HashSet<String>> = HashMap::new();

    for (koid, _ver, _ts, state) in &heads {
        if *state == LifecycleState::Deleted {
            continue;
        }
        if let Ok(ko) = k.get(ctx.clone(), koid) {
            let tn = ko.metadata.type_name.clone();
            *type_counts.entry(tn.clone()).or_insert(0) += 1;
            if let Some(t) = &ko.metadata.tenant {
                type_tenants
                    .entry(tn.clone())
                    .or_default()
                    .insert(t.clone());
            }
            let entry = type_props.entry(tn).or_default();
            for key in ko.properties.keys() {
                entry.insert(key.clone());
            }
        }
    }

    // an admin is shown every type; anyone else only the types they read an object of, so another
    // tenant's type names stay with it
    let types = if subject.roles.iter().any(|r| r == "admin") {
        k.list_types().map_err(|e| format!("{}", e))?
    } else {
        let mut seen: Vec<String> = type_counts
            .keys()
            .filter(|t| !aikoql_kernel::is_catalog_type(t))
            .cloned()
            .collect();
        seen.sort();
        seen
    };
    for t in &types {
        // justified: type with no live objects → empty lists
        let info = json!({
            "count": type_counts.get(t).copied().unwrap_or(0),
            "properties": type_props.get(t).map(|s| s.iter().collect::<Vec<_>>()).unwrap_or_default(),
            "tenants": type_tenants.get(t).map(|s| s.iter().collect::<Vec<_>>()).unwrap_or_default(),
        });
        schema.insert(t.clone(), info);
    }

    Ok(json!({
        "types": types,
        "total_types": types.len(),
        "schema": schema,
    })
    .to_string())
}

// ---------------------------------------------------------------------------
// Query explain — shows the IR plan before execution
// ---------------------------------------------------------------------------

/// `with_cost`: the cost lines, from statistics over every tenant, which only an admin is shown.
pub(crate) fn explain_endpoint(
    query: &str,
    k: &Kernel,
    subject: &Subject,
    tenant: Option<&str>,
    ontology: &OntologyRegistry,
    with_cost: bool,
) -> Result<String, String> {
    let compiled = crate::semantic_query::compile(query, subject, tenant, ontology)?;
    // P5-M3: EXPLAIN shows the logical pipeline plus each operator's
    // physical strategy (qm002) — one line per op via PhysicalPlan::summary.
    let plan = aikoql_compiler::parser::compile_physical(query).map_err(|e| e.to_string())?;
    // P5-M9 (ND-08): the cost lines show the CBO's per-op estimate and the
    // statistics freshness behind the choice (EXPLAIN COST surface).
    let mut out = json!({
        "query": query,
        "operators": plan.summary(),
        "operator_count": plan.operators.len(),
        "semantic": crate::semantic_query::explain(&compiled),
    });
    if with_cost {
        out["cost"] =
            json!(aikoql_runtime::cbo::explain_cost(k, query).map_err(|e| e.to_string())?);
    }
    Ok(out.to_string())
}

fn write_incomplete_body(stream: &mut impl Write, timed_out: bool) {
    crate::mcp_http::write_reply(
        stream,
        (
            if timed_out {
                "408 Request Timeout"
            } else {
                "400 Bad Request"
            },
            vec![],
            "text/plain; charset=utf-8",
            "incomplete request body".into(),
        ),
    );
}

pub(crate) fn handle_http(
    stream: &mut (impl Read + Write),
    peer_ip: IpAddr,
    k: &Kernel,
    sessions: &Mutex<HashMap<String, HttpSession>>,
    db_path: &Arc<String>,
    ontology: &OntologyRegistry,
    rate_limit: &Mutex<crate::rate_limiter::RateLimiter>,
    auth: &AuthResolver,
    admin: Option<&dyn aikoql_storage_v2::engine::StorageAdminApi>,
    mcp: Option<&crate::mcp_http::McpHttp>,
    stream_handoff: Option<(&mut Option<HttpConnectionPermit>, &Arc<AtomicUsize>)>,
) {
    let request_started = Instant::now();
    // Headers can span reads (a slow client, or past one TCP segment): read
    // until the blank line. shortcut: headers past 64 KB are cut, raise the
    // buffer if a client ever needs more.
    let mut buf = [0u8; 65536];
    let mut n = 0;
    while n < buf.len() && !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        if request_started.elapsed() >= HTTP_REQUEST_DEADLINE {
            return;
        }
        match stream.read(&mut buf[n..]) {
            Ok(0) | Err(_) if n == 0 => return,
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
        // not a request line (e.g. a TLS hello on this plain port): stop
        // here, the parse below drops it, instead of waiting for headers
        if !buf[0].is_ascii_uppercase() {
            break;
        }
    }
    // Read body remainder if Content-Length exceeds what we already got.
    let Some(header_end) = buf[..n].windows(4).position(|w| w == b"\r\n\r\n") else {
        return;
    };
    let req = String::from_utf8_lossy(&buf[..header_end + 4]);
    let first_line = req.lines().next().unwrap_or("");
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let path = parts[1];
    let route = path.split('?').next().unwrap_or(path);
    let mut body_bytes = buf[header_end + 4..n].to_vec();
    // If body truncated, read remainder.
    let hdr_part = req.split("\r\n\r\n").next().unwrap_or("");
    let mut content_len: Option<usize> = None;
    for line in hdr_part.lines() {
        if line.to_lowercase().starts_with("content-length:") {
            content_len = line.split(':').nth(1).and_then(|s| s.trim().parse().ok());
        }
    }
    // A document upload is read whole into memory (base64 in JSON): refuse an
    // oversized declared body before reading any of it.
    if route == "/api/v1/documents" && content_len.is_some_and(|cl| cl > MAX_DOCUMENT_BODY) {
        crate::mcp_http::write_reply(
            stream,
            (
                "413 Payload Too Large",
                vec![],
                "text/plain; charset=utf-8",
                format!("a document upload is at most {MAX_DOCUMENT_BODY} bytes"),
            ),
        );
        return;
    }
    // OAuth bodies are capped before they are read.
    if route.starts_with("/oauth/") && content_len.is_some_and(|cl| cl > crate::mcp_http::MAX_BODY)
    {
        crate::mcp_http::write_reply(
            stream,
            (
                "413 Payload Too Large",
                vec![],
                "text/plain; charset=utf-8",
                format!(
                    "an MCP request is at most {} bytes",
                    crate::mcp_http::MAX_BODY
                ),
            ),
        );
        return;
    }
    // Interchange documents can be 1 MiB decoded but need more wire space for
    // JSON escaping. MCP can carry the same tool, so its envelope shares the
    // 8 MiB wire cap even for other tool calls. Other routes keep 1 MiB.
    let body_limit = if route == "/api/v1/ontology/interchange/import" || route == "/mcp" {
        aikoql_ingestion::interchange::MAX_REQUEST_BYTES
    } else {
        crate::mcp_http::MAX_BODY
    };
    if route != "/api/v1/documents" && content_len.is_some_and(|cl| cl > body_limit) {
        crate::mcp_http::write_reply(
            stream,
            (
                "413 Payload Too Large",
                vec![],
                "text/plain; charset=utf-8",
                format!("a request body is at most {} bytes", body_limit),
            ),
        );
        return;
    }
    if let Some(cl) = content_len {
        let mut rest = [0u8; HTTP_READ_CHUNK];
        while body_bytes.len() < cl {
            if request_started.elapsed() >= HTTP_REQUEST_DEADLINE {
                write_incomplete_body(stream, true);
                return;
            }
            let extra = (cl - body_bytes.len()).min(rest.len());
            match stream.read(&mut rest[..extra]) {
                Ok(0) => {
                    write_incomplete_body(stream, false);
                    return;
                }
                Ok(n) => body_bytes.extend_from_slice(&rest[..n]),
                Err(e) => {
                    write_incomplete_body(
                        stream,
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                        ),
                    );
                    return;
                }
            }
        }
        if request_started.elapsed() >= HTTP_REQUEST_DEADLINE {
            write_incomplete_body(stream, true);
            return;
        }
        body_bytes.truncate(cl);
    }
    let body_str = match String::from_utf8(body_bytes) {
        Ok(body) => body,
        Err(_) => {
            crate::mcp_http::write_reply(
                stream,
                (
                    "400 Bad Request",
                    vec![],
                    "text/plain; charset=utf-8",
                    "request body is not UTF-8".into(),
                ),
            );
            return;
        }
    };

    // AG-52: the client address for login-rate purposes — XFF only when
    // the peer is the configured trusted proxy (per-IP layer).
    let client_ip = auth.client_ip(peer_ip, hdr_part);

    // the OAuth authorization server (discovery, registration, sign-in, tokens)
    if let Some(o) = mcp.and_then(|m| m.oauth()) {
        if let Some(reply) = o.route(method, route, path, hdr_part, &body_str, client_ip) {
            crate::mcp_http::write_reply(stream, reply);
            return;
        }
    }

    if route == "/mcp" {
        if let (Some(m), "GET") = (mcp, method) {
            if let Some((permit, stream_slots)) = stream_handoff {
                let Some(stream_permit) =
                    HttpConnectionPermit::acquire(stream_slots, crate::mcp_http::MAX_STREAMS)
                else {
                    crate::mcp_http::write_reply(
                        stream,
                        (
                            "503 Service Unavailable",
                            vec![],
                            "text/plain; charset=utf-8",
                            "too many MCP event streams".into(),
                        ),
                    );
                    return;
                };
                // Only an authenticated long-lived event stream may retain this
                // slot; ordinary HTTP capacity is released before it starts.
                *permit = Some(stream_permit);
            }
            m.stream(hdr_part, stream); // the session's event stream, held open
            return;
        }
        let reply = match mcp {
            Some(m) => m.handle(method, hdr_part, &body_str, k, db_path, rate_limit, admin),
            None => (
                "401 Unauthorized",
                vec![("WWW-Authenticate", "Bearer".to_string())],
                "text/plain; charset=utf-8",
                "MCP over HTTP needs --tcp-token or [auth] logins (OAuth)".to_string(),
            ),
        };
        crate::mcp_http::write_reply(stream, reply);
        return;
    }

    if method == "POST" && route == "/api/login/cloud" {
        crate::mcp_http::write_reply(stream, cloud_studio_login(hdr_part, &body_str, sessions));
        return;
    }

    // Extract token from query string or Authorization header.
    let token = extract_token(path, &req);

    if cookie_write_without_csrf(method, path, &req) {
        let body = json!({"error": "missing X-Aikoql-Csrf header"}).to_string();
        let mut resp = format!(
            "HTTP/1.0 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (k, v) in api_rest::cors_headers() {
            resp.push_str(&format!("{}: {}\r\n", k, v));
        }
        resp.push_str("\r\n");
        resp.push_str(&body);
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    // CORS preflight.
    if method == "OPTIONS" {
        let (status, ct, body) = api_rest::cors_preflight();
        let mut resp = format!(
            "HTTP/1.0 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
            status,
            ct,
            body.len()
        );
        for (k, v) in api_rest::cors_headers() {
            resp.push_str(&format!("{}: {}\r\n", k, v));
        }
        resp.push_str("\r\n");
        resp.push_str(&body);
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    // REST API v1 routes — handled separately, return early.
    if route.starts_with("/api/v1/") {
        let (status, ct, body) = api_rest::route_v1(
            method,
            path,
            &body_str,
            k,
            db_path.as_str(),
            sessions,
            token.clone(),
            rate_limit,
            admin,
        );
        let mut resp = format!(
            "HTTP/1.0 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
            status,
            ct,
            body.len()
        );
        for (h, v) in api_rest::cors_headers() {
            resp.push_str(&format!("{}: {}\r\n", h, v));
        }
        resp.push_str("\r\n");
        resp.push_str(&body);
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    // ADR-0008: the same-origin fabric mount. Studio's CSP is `connect-src 'self'`, so the
    // browser calls /fabric/* and this server relays an allowlisted set of paths. A Studio
    // session is still required; the proxy forwards no Cookie and adds its own service token.
    if route.starts_with("/fabric/") {
        let subject = match fabric_subject(token.as_deref(), &req, sessions, auth) {
            Ok(subject) => subject,
            Err((status, error)) => {
                crate::mcp_http::write_reply(
                    stream,
                    (
                        status,
                        Vec::new(),
                        "application/json",
                        json!({"error": error}).to_string(),
                    ),
                );
                return;
            }
        };
        // The session's user is asserted to the fabric per request, so the same Studio login is
        // the fabric identity. No shared service credential speaks for everyone.
        crate::mcp_http::write_reply(
            stream,
            crate::fabric::route(method, route, path, &body_str, &subject),
        );
        return;
    }

    // Enterprise (Task 8): the admin API — /api/license for any
    // authenticated session; the user routes dispatch only when the
    // multi-user store is open (they are gated admin-only inside
    // route_admin with the T6 live-role check). Community mode has no
    // store: those paths fall through to the v0.4.0 404, byte-for-byte —
    // no 401, no JSON, no "user store unavailable". Task 9 adds
    // /api/audit-export under the audit-export flag, same fall-through.
    let admin_reply = if route == "/api/license"
        || ((route == "/api/users" || route.starts_with("/api/users/"))
            && crate::session::users().is_some())
    {
        let (status, ct, body) =
            api_rest::route_admin(method, route, &body_str, sessions, token.as_deref());
        Some((status, ct, Vec::new(), body))
    } else if route == "/api/audit-export"
        && crate::license::LICENSE_STATE
            .get()
            .is_some_and(|s| s.features.audit_export)
    {
        Some(api_rest::route_audit_export(
            sessions,
            token.as_deref(),
            db_path.as_str(),
        ))
    } else {
        None
    };
    if let Some((status, ct, extra_headers, body)) = admin_reply {
        let mut resp = format!(
            "HTTP/1.0 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
            status,
            ct,
            body.len()
        );
        for (h, v) in extra_headers {
            resp.push_str(&format!("{h}: {v}\r\n"));
        }
        for (h, v) in api_rest::cors_headers() {
            resp.push_str(&format!("{}: {}\r\n", h, v));
        }
        resp.push_str("\r\n");
        resp.push_str(&body);
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    // Enterprise SSO (Task 5): /api/login/sso starts an IdP sign-in and
    // /oidc/callback finishes it. Without an oidc_sso license + OIDC config
    // (gate() None) these 404 — the v0.4.0 surface is byte-for-byte unchanged.
    if let Some(reply) = sso_routes(method, route, path, sessions, auth, mcp) {
        crate::mcp_http::write_reply(stream, reply);
        return;
    }

    let mut set_cookie: Option<String> = None;
    let legacy_tenant = if legacy_read(route) {
        api_rest::tenant_gate(method, path, &body_str, token.as_deref(), sessions, db_path)
    } else {
        Ok(None)
    };
    let scoped = |s: Option<Subject>| {
        s.map(|s| match &legacy_tenant {
            Ok(Some(t)) => s.in_tenant(t.as_str()),
            _ => s,
        })
    };
    let (status, content_type, body) = match route {
        "/ui" => (
            "200 OK",
            "text/html; charset=utf-8",
            graph_ui::GRAPH_UI_HTML.to_string(),
        ),
        "/" | "/studio" | "/studio-next" | "/studio-next/" => (
            "200 OK",
            "text/html; charset=utf-8",
            studio::STUDIO_NEXT_HTML.to_string(),
        ),
        "/studio-next/assets/app.js" => (
            "200 OK",
            "application/javascript; charset=utf-8",
            studio::STUDIO_NEXT_JS.to_string(),
        ),
        "/studio-next/assets/app.css" => (
            "200 OK",
            "text/css; charset=utf-8",
            studio::STUDIO_NEXT_CSS.to_string(),
        ),
        "/studio-next/agent-memory-benchmark-2026-12-31.json" => (
            "200 OK",
            "application/json; charset=utf-8",
            studio::STUDIO_NEXT_MEMORY_BENCHMARK.to_string(),
        ),
        "/studio-next/ask-widget.js" => (
            "200 OK",
            "application/javascript; charset=utf-8",
            studio::STUDIO_NEXT_ASK_WIDGET_JS.to_string(),
        ),
        "/studio-next/vis-network.js" => (
            "200 OK",
            "application/javascript; charset=utf-8",
            studio::STUDIO_NEXT_VIS_JS.to_string(),
        ),
        // PROD-4: three questions, three answers. Liveness consults no
        // state (the process answered); readiness is by traffic class —
        // a standby is ready for reads and not for writes.
        "/livez" => (
            "200 OK",
            "application/json",
            json!({"status": "ok"}).to_string(),
        ),
        "/readyz" | "/readyz/write" => {
            let node = crate::node::state();
            let ready = if path == "/readyz" {
                node.read_ready()
            } else {
                node.write_ready()
            };
            let status = if ready {
                "200 OK"
            } else {
                "503 Service Unavailable"
            };
            (status, "application/json", node.to_json().to_string())
        }
        "/health" => {
            let uptime = SERVER_START
                .get()
                .map(|s| s.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            // PRR-3: surface semantic readiness alongside server health.
            let sem = crate::semantic_status_snapshot();
            let body = json!({
                "status": "ok",
                "node": crate::node::state().to_json(),
                "uptime_seconds": (uptime * 10.0).round() / 10.0,
                "semantic": {"state": sem.state, "detail": sem.detail},
            })
            .to_string();
            ("200 OK", "application/json", body)
        }
        "/metrics" => {
            let body = prometheus_metrics(k, admin);
            ("200 OK", "text/plain; version=0.0.4", body)
        }
        // PROD-5: one machine-readable answer to "what is this node and
        // how are its dependencies" — the facts behind the probes and the
        // scrape, no data and no secrets (unauthenticated like both).
        "/status" => (
            "200 OK",
            "application/json",
            status_report(admin).to_string(),
        ),
        "/api/login/options" if method == "GET" => (
            "200 OK",
            "application/json",
            json!({
                "sso": crate::oidc::gate().is_some(),
                "cloud_url": cloud_studio_config().map(|(_, _, origin)| format!("{origin}/console")),
            }).to_string(),
        ),
        "/api/login" if method == "POST" => {
            match handle_login(&body_str, sessions, auth, client_ip) {
                Ok(token) => {
                    set_cookie = Some(session_cookie_header(&token, auth.ttl_secs(), &req));
                    (
                        "200 OK",
                        "application/json",
                        json!({"token": token}).to_string(),
                    )
                }
                Err((status, e)) => (status, "application/json", json!({"error": e}).to_string()),
            }
        }
        // who the cookie/Bearer session is, so Studio can resume after a reload
        "/api/session" if method == "GET" => match validate_token(token.as_deref(), sessions) {
            Some(s) => (
                "200 OK",
                "application/json",
                json!({
                    "username": s.name,
                    "roles": s.roles,
                    "cloud_account_url": s.tenant.as_ref().and_then(|_| cloud_studio_config())
                        .map(|(_, _, origin)| format!("{origin}/console#account")),
                    "project_org": std::env::var("AIKOQL_PROJECT_ORG").ok().filter(|org| !org.is_empty())
                }).to_string(),
            ),
            None => (
                "401 Unauthorized",
                "application/json",
                json!({"error": "login required"}).to_string(),
            ),
        },
        "/api/logout" if method == "POST" => {
            if let Some(t) = token.as_deref() {
                sessions.lock().unwrap().remove(t); // justified: Mutex poison is unrecoverable
            }
            set_cookie = Some(session_cookie_header("", 0, &req));
            (
                "200 OK",
                "application/json",
                json!({"ok": true}).to_string(),
            )
        }
        // the console's older read routes check the tenant a call names, as /api/v1 does
        _p if legacy_read(route) && legacy_tenant.is_err() => {
            let (code, body) = legacy_tenant.clone().err().unwrap_or((400, J::Null));
            (
                if code == 403 {
                    "403 Forbidden"
                } else {
                    "400 Bad Request"
                },
                "application/json",
                body.to_string(),
            )
        }
        // P3-M1 (auth005/auth006): the pre-v1 route aliases are part of the
        // same surface — session required, and graph runs as the session's
        // subject (never the old hardcoded graph-browser admin).
        _p if route.starts_with("/api/graph") => {
            match scoped(validate_token(token.as_deref(), sessions)) {
                Some(s) => match graph_api(k, path, &s) {
                    Ok(b) => ("200 OK", "application/json", b),
                    Err(e) if e == "document not found in selected tenant" => (
                        "404 Not Found",
                        "application/json",
                        json!({"error": "document not found in selected tenant"}).to_string(),
                    ),
                    Err(e) => ("500 Internal Server Error", "text/plain", e),
                },
                None => (
                    "401 Unauthorized",
                    "application/json",
                    json!({"error": "login required"}).to_string(),
                ),
            }
        }
        _p if route.starts_with("/api/schema") => {
            match scoped(validate_token(token.as_deref(), sessions)) {
                Some(s) => match schema_endpoint(k, &s) {
                    Ok(b) => ("200 OK", "application/json", b),
                    Err(e) => (
                        "500 Internal Server Error",
                        "application/json",
                        json!({"error": e, "code": "INTERNAL"}).to_string(),
                    ),
                },
                None => (
                    "401 Unauthorized",
                    "application/json",
                    json!({"error": "login required"}).to_string(),
                ),
            }
        }
        _p if route.starts_with("/api/explain") => {
            match scoped(validate_token(token.as_deref(), sessions)) {
                Some(s) => {
                    let query = parse_query_param(path, "query");
                    let tenant_deref = legacy_tenant.as_ref().ok().and_then(|t| t.as_deref());
                    let with_cost = s.roles.iter().any(|r| r == "admin");
                    match explain_endpoint(&query, k, &s, tenant_deref, ontology, with_cost) {
                        Ok(b) => ("200 OK", "application/json", b),
                        Err(e) => (
                            "400 Bad Request",
                            "application/json",
                            json!({"error": e, "code": "PARSE_ERROR"}).to_string(),
                        ),
                    }
                }
                None => (
                    "401 Unauthorized",
                    "application/json",
                    json!({"error": "login required"}).to_string(),
                ),
            }
        }
        _p if route.starts_with("/api/aikoql") => {
            // R9: the REST subject is scoped to the checked tenant — the kernel confines every
            // read/write to that tenant's objects
            let session = scoped(validate_token(token.as_deref(), sessions));
            if let Some(session) = session {
                let query = parse_query_param(path, "query");
                let tenant_deref = legacy_tenant.as_ref().ok().and_then(|t| t.as_deref());
                let mode = parse_query_param(path, "mode");
                match crate::semantic_query::Mode::parse(Some(&mode)).and_then(|mode| {
                    aikoql_endpoint(k, &query, &session, tenant_deref, ontology, mode)
                }) {
                    Ok(b) => ("200 OK", "application/json", b),
                    // the same status as POST /api/v1/aikoql gives this code
                    Err(e) if e.starts_with(crate::error_codes::UNKNOWN_CONCEPT) => (
                        "404 Not Found",
                        "application/json",
                        json!({"error": e}).to_string(),
                    ),
                    Err(e) => (
                        "400 Bad Request",
                        "application/json",
                        json!({"error": e}).to_string(),
                    ),
                }
            } else {
                (
                    "401 Unauthorized",
                    "application/json",
                    json!({"error": "login required"}).to_string(),
                )
            }
        }
        _ => ("404 Not Found", "text/plain", "Not Found\n".into()),
    };

    let mut resp = format!(
        "HTTP/1.0 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
        status,
        content_type,
        body.len(),
    );
    // CORS headers on all responses.
    for (k, v) in api_rest::cors_headers() {
        resp.push_str(&format!("{}: {}\r\n", k, v));
    }
    if let Some(c) = &set_cookie {
        resp.push_str(&format!("Set-Cookie: {c}\r\n"));
    }
    if matches!(route, "/" | "/studio" | "/studio-next" | "/studio-next/") {
        for (k, v) in studio::STUDIO_HEADERS {
            resp.push_str(&format!("{}: {}\r\n", k, v));
        }
    }
    resp.push_str("\r\n");
    resp.push_str(&body);
    let _ = stream.write_all(resp.as_bytes());
}

/// Task 5: the Studio SSO entry and the IdP callback. None for any other
/// route (and for everything when OIDC is not active).
fn sso_routes(
    method: &str,
    route: &str,
    path: &str,
    sessions: &Mutex<HashMap<String, HttpSession>>,
    auth: &AuthResolver,
    mcp: Option<&crate::mcp_http::McpHttp>,
) -> Option<crate::mcp_http::Reply> {
    match (method, route) {
        ("GET", "/api/login/sso") => {
            let provider = crate::oidc::gate()?;
            let verifier = crate::oidc::pkce_verifier();
            // no resume: the callback mints a Studio session
            let state = crate::session::oidc_flows().begin(verifier.clone(), None);
            let url = match provider.authorize_url(&state, &verifier) {
                Ok(u) => u,
                Err(e) => {
                    tracing::warn!(error = %e, "OIDC authorize URL failed");
                    return Some((
                        "500 Internal Server Error",
                        vec![],
                        "text/plain; charset=utf-8",
                        format!("OIDC sign-in is not available: {e}\n"),
                    ));
                }
            };
            let mut h = vec![("Cache-Control", "no-store".to_string())];
            h.push(("Location", url));
            Some(("302 Found", h, "text/plain", String::new()))
        }
        ("GET", "/oidc/callback") => Some(callback(path, sessions, auth, mcp)),
        _ => None,
    }
}

#[cfg(test)]
mod cloud_studio_tests {
    use super::*;

    #[test]
    fn hosted_session_keeps_project_tenant_and_cannot_switch_fabric_workspace() {
        let sessions = Mutex::new(HashMap::new());
        let token = mint_scoped_session(
            &sessions,
            "cloud:fixture",
            vec!["editor".into()],
            90,
            Some("acme".into()),
        )
        .unwrap();
        let token = Some(token.as_str());
        let subject = validate_token(token, &sessions).unwrap();
        assert_eq!(subject.tenant.as_deref(), Some("acme"));
        assert_eq!(live_roles(token, &sessions).unwrap(), vec!["editor"]);

        let auth = AuthResolver::new(Vec::new(), None, 90);
        assert!(fabric_subject(token, "X-Aikoql-Tenant: other", &sessions, &auth).is_err());
        assert_eq!(
            fabric_subject(token, "", &sessions, &auth)
                .unwrap()
                .tenant
                .as_deref(),
            Some("acme"),
        );
    }
}

fn cloud_studio_config() -> Option<(String, String, String)> {
    let url = std::env::var("AIKOQL_CLOUD_STUDIO_URL").ok()?;
    let token = std::env::var("AIKOQL_CLOUD_STUDIO_TOKEN").ok()?;
    let parsed = url::Url::parse(&url).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path().is_empty()
        || !parsed.path().ends_with("/studio/redeem")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || token.is_empty()
    {
        return None;
    }
    let origin = match std::env::var("AIKOQL_CLOUD_STUDIO_ORIGIN") {
        Ok(value) => {
            let origin = url::Url::parse(&value).ok()?;
            if origin.scheme() != "https"
                || !origin.username().is_empty()
                || origin.password().is_some()
                || origin.path() != "/"
                || origin.query().is_some()
                || origin.fragment().is_some()
            {
                return None;
            }
            origin.origin().ascii_serialization()
        }
        Err(std::env::VarError::NotPresent) => parsed.origin().ascii_serialization(),
        Err(_) => return None,
    };
    Some((url, token, origin))
}

#[derive(serde::Deserialize)]
struct CloudStudioGrant {
    subject: String,
    org: String,
    role: String,
    ttl: u64,
}

fn cloud_studio_login(
    headers: &str,
    body: &str,
    sessions: &Mutex<HashMap<String, HttpSession>>,
) -> crate::mcp_http::Reply {
    let failed = |status| {
        (
            status,
            vec![("Cache-Control", "no-store".into())],
            "text/plain; charset=utf-8",
            "Studio sign-in could not be completed. Open the project again in AIKOQL Cloud.".into(),
        )
    };
    let Some((url, secret, origin)) = cloud_studio_config() else {
        return failed("404 Not Found");
    };
    let origins: Vec<&str> = headers
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("origin").then_some(value.trim())
        })
        .collect();
    if origins.as_slice() != [origin.as_str()] {
        return failed("403 Forbidden");
    }
    let Some(code) = body.strip_prefix("code=").filter(|code| {
        code.len() == 43
            && code
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    }) else {
        return failed("400 Bad Request");
    };
    let mut agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(3))
        .timeout(Duration::from_secs(6));
    match std::env::var("AIKOQL_CLOUD_STUDIO_CA") {
        Ok(path) => {
            let Ok(tls) = crate::tls::read(&path).and_then(|pem| crate::tls::client_config(&pem))
            else {
                return failed("503 Service Unavailable");
            };
            agent = agent.tls_config(tls);
        }
        Err(std::env::VarError::NotPresent) => {}
        Err(_) => return failed("503 Service Unavailable"),
    }
    let result = agent
        .build()
        .post(&url)
        .set("Authorization", &format!("Bearer {secret}"))
        .set("Content-Type", "application/json")
        .send_string(&json!({"code": code}).to_string());
    let Ok(result) = result else {
        return failed("401 Unauthorized");
    };
    if result.status() != 200 {
        return failed("401 Unauthorized");
    }
    let Ok(grant) = serde_json::from_reader::<_, CloudStudioGrant>(result.into_reader().take(8192))
    else {
        return failed("502 Bad Gateway");
    };
    if !matches!(grant.role.as_str(), "viewer" | "editor")
        || grant.subject.is_empty()
        || grant.subject.len() > 256
        || !crate::users::valid_tenant(&grant.org)
        || std::env::var("AIKOQL_PROJECT_ORG").as_deref().ok() != Some(grant.org.as_str())
        || !(1..=900).contains(&grant.ttl)
    {
        return failed("403 Forbidden");
    }
    let Ok(token) = mint_scoped_session(
        sessions,
        &format!("cloud:{}", grant.subject),
        vec![grant.role],
        grant.ttl,
        Some(grant.org),
    ) else {
        return failed("500 Internal Server Error");
    };
    (
        "303 See Other",
        vec![
            ("Location", "/studio-next/#cloud".into()),
            ("Cache-Control", "no-store".into()),
            ("Set-Cookie", format!(
                "{SESSION_COOKIE}={token}; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age={}", grant.ttl
            )),
        ],
        "text/plain; charset=utf-8",
        String::new(),
    )
}

/// /oidc/callback — the IdP sends the browser back here with code+state.
/// Exchange → upsert the user → either resume the interrupted MCP authorize
/// (issue its code) or mint a Studio session.
fn callback(
    path: &str,
    sessions: &Mutex<HashMap<String, HttpSession>>,
    auth: &AuthResolver,
    mcp: Option<&crate::mcp_http::McpHttp>,
) -> crate::mcp_http::Reply {
    let page = |status: &'static str, msg: String| {
        (
            status,
            vec![],
            "text/plain; charset=utf-8",
            format!("{msg}\n"),
        )
    };
    let Some(provider) = crate::oidc::gate() else {
        return page("404 Not Found", "OIDC is not configured".into());
    };
    let code = parse_query_param(path, "code");
    let state = parse_query_param(path, "state");
    let flow = match crate::session::oidc_flows().take(&state) {
        Some(f) => f,
        None => return page("400 Bad Request", "unknown or used OIDC state".into()),
    };
    let claims = match provider.exchange(&code, &flow.verifier) {
        Ok(c) => c,
        Err(e) => return page("401 Unauthorized", format!("OIDC sign-in failed: {e}")),
    };
    // Final review I-4: the bootstrap admin's sub is reserved — an IdP
    // identity colliding with it must never overwrite the break-glass row
    // (the store refuses too; this gives the clean status).
    if claims.sub == crate::users::ADMIN_SUB {
        return page(
            "403 Forbidden",
            format!(
                "the break-glass admin '{}' cannot sign in via SSO",
                crate::users::ADMIN_SUB
            ),
        );
    }
    let roles = claims.studio_roles();
    // the store is authoritative: first login inserts, later logins refresh
    if let Some(store) = crate::session::users() {
        let store = store.lock().unwrap(); // justified: Mutex poison is unrecoverable
        if let Err(e) = store.refresh_oidc_user(
            &claims.sub,
            claims.name.as_deref(),
            &roles,
            claims.cloud_tenant(),
        ) {
            drop(store);
            return page("500 Internal Server Error", format!("user store: {e}"));
        }
    }
    match flow.resume {
        Some(pending) => {
            // the interrupted MCP sign-in continues: issue its code
            let Some(oauth) = mcp.and_then(|m| m.oauth()) else {
                return page("404 Not Found", "OAuth is not configured".into());
            };
            oauth.finish_sso(&pending, &claims.sub)
        }
        None => {
            // Studio login: a session token, handed to the overlay via the
            // home redirect's URL fragment (fragments never reach servers,
            // proxies or Referer; the page's api() sends authToken as a
            // query param itself).
            let token = match mint_session(sessions, &claims.sub, roles, auth.ttl_secs()) {
                Ok(t) => t,
                Err(e) => return page("500 Internal Server Error", format!("session: {e}")),
            };
            let user = enc_query(&claims.sub);
            let home = std::env::var("AIKOQL_SSO_REDIRECT_PATH")
                .ok()
                .filter(|s| s.starts_with('/'))
                .unwrap_or_else(|| "/".to_string());
            let mut h = vec![("Cache-Control", "no-store".to_string())];
            h.push(("Location", format!("{home}#token={token}&user={user}")));
            ("302 Found", h, "text/plain", String::new())
        }
    }
}

/// Percent-encoding for the callback's home redirect (a sub may carry
/// characters that would break the fragment).
fn enc_query(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// PROD-5 — the `/status` body: version, the node (role, term, readiness
/// by traffic class), replication (head seq, each standby's lag), the HA
/// lease and the archive when this node runs them, and storage stats.
/// Everything is read from counters the serving loops already keep — no
/// scan, so a probe-rate caller is harmless.
pub(crate) fn status_report(admin: Option<&dyn aikoql_storage_v2::engine::StorageAdminApi>) -> J {
    let head = admin.map_or(0, |a| a.last_seq());
    let standbys = crate::replication::LEADER.get().map_or(json!([]), |acked| {
        crate::replication::standbys_json(acked, head)
    });
    let deps = &crate::node::DEPS;
    // why the engine refuses writes, when it does (null while it writes)
    let mut node = crate::node::state().to_json();
    node["write_fence"] = json!(crate::node::engine_fence());
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "node": node,
        "replication": {"head_seq": head, "standbys": standbys},
        "lease": deps.lease_json(),
        "archive": deps.archive_json(head),
        "storage": crate::tools::admin::tool_storage_stats(admin).unwrap_or(J::Null),
        "uptime_seconds": SERVER_START.get().map_or(0.0, |s| s.elapsed().as_secs_f64()),
    })
}

pub(crate) fn prometheus_metrics(
    k: &Kernel,
    admin: Option<&dyn aikoql_storage_v2::engine::StorageAdminApi>,
) -> String {
    // R4: a storage failure must not render as "0 objects" — it is logged per
    // scrape and surfaced via the aikoql_metrics_error gauge.
    let mut metrics_error = 0u8;
    let (seq, _) = k.journal_head().unwrap_or_else(|e| {
        eprintln!("metrics: journal_head: {}", e);
        metrics_error = 1;
        (0, [0u8; 32])
    });
    let heads = k.scan_heads().unwrap_or_else(|e| {
        eprintln!("metrics: scan_heads: {}", e);
        metrics_error = 1;
        Vec::new()
    });
    let active = heads
        .iter()
        .filter(|(_, _, _, s)| *s != LifecycleState::Deleted)
        .count();
    let uptime = SERVER_START
        .get()
        .map(|s| s.elapsed().as_secs_f64())
        .unwrap_or(0.0);

    // P3-M2 (§57): storage gauges ride the same scrape; None = non-v2 backend.
    let mut storage_metrics = String::new();
    if let Some(admin) = admin {
        match admin.storage_stats() {
            Ok(s) => {
                storage_metrics = format!(
                    "# HELP aikoql_storage_wal_bytes WAL bytes appended by the storage engine.\n\
                 # TYPE aikoql_storage_wal_bytes counter\n\
                 aikoql_storage_wal_bytes {}\n\
                 # HELP aikoql_storage_segment_bytes Bytes in live segments.\n\
                 # TYPE aikoql_storage_segment_bytes gauge\n\
                 aikoql_storage_segment_bytes {}\n\
                 # HELP aikoql_storage_compaction_backlog_bytes L0 bytes awaiting compaction.\n\
                 # TYPE aikoql_storage_compaction_backlog_bytes gauge\n\
                 aikoql_storage_compaction_backlog_bytes {}\n",
                    s.write.wal_bytes, s.segments.bytes, s.write.compaction_backlog_bytes
                )
            }
            Err(e) => {
                eprintln!("metrics: storage_stats: {}", e);
                metrics_error = 1;
            }
        }
    }

    // MRFC-0080 R3c-2: a serving leader's replication lag rides the scrape
    if let (Some(acked), Some(admin)) = (crate::replication::LEADER.get(), admin) {
        storage_metrics.push_str(&crate::replication::metrics(acked, admin.last_seq()));
    }
    // PROD-5: the node's role and term, and the lease and archive it runs
    storage_metrics.push_str(&crate::node::DEPS.metrics(crate::node::state()));
    // P1-6: active global ontology version gauge (0 when none is published; flags metrics_error on lookup failure)
    let active_ont_version = match crate::http::active_ontology_result(k, None) {
        Ok(Some((ko, _))) => ko.version,
        Ok(None) => 0,
        Err(e) => {
            eprintln!("metrics: active_ontology: {}", e);
            metrics_error = 1;
            0
        }
    };
    storage_metrics.push_str(&format!(
        "# HELP aikoql_ontology_active_version Active global ontology version (0 if none).\n\
         # TYPE aikoql_ontology_active_version gauge\n\
         aikoql_ontology_active_version {active_ont_version}\n"
    ));

    format!(
        "# HELP aikoql_journal_seq Monotonically increasing journal sequence number.\n\
         # TYPE aikoql_journal_seq counter\n\
         aikoql_journal_seq {}\n\
         # HELP aikoql_objects_total Total committed head objects.\n\
         # TYPE aikoql_objects_total gauge\n\
         aikoql_objects_total {}\n\
         # HELP aikoql_objects_active Active (non-deleted) head objects.\n\
         # TYPE aikoql_objects_active gauge\n\
         aikoql_objects_active {}\n\
         # HELP aikoql_uptime_seconds Server uptime in seconds.\n\
         # TYPE aikoql_uptime_seconds gauge\n\
         aikoql_uptime_seconds {:.1}\n\
         # HELP aikoql_metrics_error 1 if a store read failed during scrape.\n\
         # TYPE aikoql_metrics_error gauge\n\
         aikoql_metrics_error {}\n\
         {}",
        seq,
        heads.len(),
        active,
        uptime,
        metrics_error,
        storage_metrics
    ) + &crate::observability::prometheus_tool_metrics()
        + &crate::observability::prometheus_recall_metrics()
        + &crate::observability::prometheus_source_metrics()
        + &crate::observability::prometheus_ontology_metrics()
        + &crate::observability::prometheus_metric_query_metrics()
        + &crate::observability::prometheus_governance_metrics()
        + &crate::observability::prometheus_import_metrics()
        + &crate::observability::prometheus_semantic_query_metrics()
}

// ---------------------------------------------------------------------------
// R7: metrics endpoint spawn, moved from main().
// ---------------------------------------------------------------------------

/// Spawn the Prometheus metrics HTTP endpoint on its own thread.
pub(crate) fn spawn_metrics(
    kernel: Arc<Kernel>,
    ontology: Arc<OntologyRegistry>,
    addr: String,
    db_path: Arc<String>,
    max_http_connections: usize,
    rate_limit: Arc<Mutex<crate::rate_limiter::RateLimiter>>,
    auth: Arc<AuthResolver>,
    admin: Option<Arc<dyn aikoql_storage_v2::engine::StorageAdminApi>>,
    tls: Option<Arc<rustls::ServerConfig>>,
    mcp: Option<Arc<crate::mcp_http::McpHttp>>,
) {
    info!(addr = %addr, max_http_connections, https = tls.is_some(), mcp_http = mcp.is_some(), "metrics HTTP server started");
    thread::spawn(move || {
        serve_metrics(
            kernel,
            ontology,
            &addr,
            &db_path,
            max_http_connections,
            rate_limit,
            auth,
            admin,
            tls,
            mcp,
        )
    });
}

#[cfg(test)]
mod token_tests {
    use super::extract_token;

    #[test]
    fn bearer_header_name_is_case_insensitive() {
        // Header names are case-insensitive (RFC 9110); a client that sends
        // `authorization:` must authenticate like one that sends `Authorization:`.
        for name in ["Authorization", "authorization", "AUTHORIZATION"] {
            let req = format!("GET /api/x HTTP/1.1\r\nHost: h\r\n{name}: Bearer tok-1\r\n\r\n");
            assert_eq!(
                extract_token("/api/x", &req).as_deref(),
                Some("tok-1"),
                "{name}"
            );
        }
    }

    #[test]
    fn the_session_cookie_is_the_last_resort_after_header_and_query() {
        let cookie = "GET /x HTTP/1.1\r\nCookie: a=1; aikoql_session=ck-1; b=2\r\n\r\n";
        assert_eq!(extract_token("/x", cookie).as_deref(), Some("ck-1"));
        let both =
            "GET /x HTTP/1.1\r\ncookie: aikoql_session=ck-1\r\nAuthorization: Bearer hd-1\r\n\r\n";
        assert_eq!(extract_token("/x", both).as_deref(), Some("hd-1"));
        assert_eq!(extract_token("/x?token=q-1", both).as_deref(), Some("q-1"));
        let other = "GET /x HTTP/1.1\r\nCookie: aikoql_sessionx=no\r\n\r\n";
        assert_eq!(extract_token("/x", other), None);
    }

    #[test]
    fn query_token_still_works_for_existing_clients() {
        assert_eq!(
            extract_token("/api/x?token=abc", "GET /api/x?token=abc HTTP/1.0\r\n\r\n").as_deref(),
            Some("abc")
        );
    }
}
