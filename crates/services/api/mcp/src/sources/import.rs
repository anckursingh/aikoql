//! `POST /api/v1/sources/import`: copy chosen containers of a source into the
//! knowledge base as objects typed by the physical container name.

use super::introspect::{neo4j_connector, scrub, GATE};
use super::{
    args_obj, audit, find_source, name_arg, store, tenant_arg, SourceKind, INVALID, NO_SCHEMA,
};
use crate::derived_ids::{identity_koid, live_koid};
use crate::imports::{fresh_run_id, ImportSink};
use crate::{json, Kernel, Subject, J};
use aikoql_ingestion::physical_type;
use aikoql_kernel::{Direction, KnowledgeObject, LinkDef, RelationshipRef, Value, KOID};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Rows of one container, capped; `true` = the container had more.
type Fetched = (Vec<KnowledgeObject>, bool);

fn fetch(
    kind: SourceKind,
    conn: &str,
    database: &str,
    ms: u64,
    container: &str,
    tenant: Option<&str>,
    cap: u64,
    deadline: std::time::Duration,
) -> Result<Fetched, String> {
    // the budget covers the open/connect too, so the driver stops when the gate would
    let started = std::time::Instant::now();
    let left = || deadline.saturating_sub(started.elapsed());
    match kind {
        SourceKind::Sqlite => {
            let c = aikoql_sqlite::SqliteConnector::open_read_only(conn, ms)?.with_deadline(left());
            let schema = c.introspect_table_with(container, false)?;
            c.import_table_limited(&schema, tenant, cap)
        }
        SourceKind::Postgres => {
            let mut c = aikoql_postgres::PostgresConnector::connect_with_timeout(conn, Some(ms))?;
            c.read_only_session()?;
            let schema = c.introspect_table_with(container, false)?;
            c.import_table_limited(&schema, tenant, cap)
        }
        SourceKind::Mongodb => {
            let c = aikoql_mongodb::MongoConnector::connect_with_timeout(conn, database, Some(ms))?
                .with_deadline(left());
            let schema = aikoql_mongodb::CollectionSchema {
                name: container.to_string(),
                document_count: 0,
                properties: Vec::new(),
            };
            c.import_collection_limited(&schema, tenant, cap)
        }
        // a graph is read whole by `fetch_neo4j` (relationships need every label), never per container
        SourceKind::Neo4j => Err("neo4j containers are imported as one graph".to_string()),
        SourceKind::Clickhouse => {
            let c = aikoql_clickhouse::ClickHouseConnector::connect_with_timeout(
                conn,
                database,
                Some(ms),
            )?;
            let t = c.introspect_table(container)?;
            c.import_table_limited(&t, tenant, cap)
        }
    }
}

/// Nodes of the chosen labels, with the relationships between them, per label.
///
/// Relationships whose other end is outside the selection (or beyond the row
/// cap) are left out: nothing may point at an object that was not imported.
/// Properties of a relationship ride on its start node as `rel:<TYPE>` lists
/// (RelationshipRef has no properties), each map tagged with the target KOID.
/// Rows of one Neo4j label, capped, plus how many multi-label nodes were owned by an earlier label.
type FetchedNeo4j = (Vec<KnowledgeObject>, bool, u64);

fn fetch_neo4j(
    conn: &str,
    ms: u64,
    labels: &[String],
    rel_types: &[String],
    tenant: Option<&str>,
    cap: u64,
) -> Result<BTreeMap<String, FetchedNeo4j>, String> {
    let c = neo4j_connector(conn, ms)?;
    let mut sorted: Vec<&String> = labels.iter().collect();
    sorted.sort();
    let (mut ids, mut seen) = (HashMap::new(), HashSet::new());
    let mut by_label: BTreeMap<String, FetchedNeo4j> = BTreeMap::new();
    for label in sorted {
        let (objects, id_map, cut) = c.import_nodes_limited(label, tenant, cap)?;
        for (elem, koid) in id_map {
            ids.entry(elem).or_insert(koid);
        }
        // a node under two labels is one object: the first sorted label owns it
        let before_len = objects.len();
        let kept: Vec<KnowledgeObject> = objects
            .into_iter()
            .filter(|o| seen.insert(o.koid))
            .collect();
        let dropped = (before_len - kept.len()) as u64;
        by_label.insert(label.clone(), (kept, cut, dropped));
    }
    let mut refs: HashMap<KOID, Vec<RelationshipRef>> = HashMap::new();
    let mut props: HashMap<KOID, BTreeMap<String, Vec<Value>>> = HashMap::new();
    let mut types: Vec<&String> = rel_types.iter().collect();
    types.sort();
    types.dedup();
    for rt in types {
        for (rel, src, tgt, rprops) in c.import_relationships(rt, &ids)? {
            let mut m = rprops;
            m.insert("target".to_string(), Value::Text(tgt.to_hex()));
            refs.entry(src).or_default().push(rel);
            props
                .entry(src)
                .or_default()
                .entry(format!("rel:{rt}"))
                .or_default()
                .push(Value::Map(m));
        }
    }
    for (objects, _, _) in by_label.values_mut() {
        for ko in objects.iter_mut() {
            ko.relationships = refs.remove(&ko.koid).unwrap_or_default();
            for (key, list) in props.remove(&ko.koid).unwrap_or_default() {
                ko.properties.insert(key, Value::List(list));
            }
        }
    }
    Ok(by_label)
}

/// The identity key of each container: the one the published ontology declares, else the
/// source's own (primary key, unique constraint, replacing engine's sorting key). The import
/// derives every keyed row's id from it, typed, so how a provider prints a key never decides
/// which row is which. A graph's nodes keep their element ids unless the ontology declares a
/// key: its edges are drawn between those ids in the same read.
fn identity_keys(
    src: &super::SourceConfig,
    snapshot: &aikoql_ingestion::ConnectorMetadata,
    mappings: &[aikoql_kernel::MappingEntry],
) -> BTreeMap<String, Vec<String>> {
    let published: BTreeMap<String, Vec<String>> = mappings
        .iter()
        .filter(|m| !m.identity.is_empty())
        .map(|m| (m.physical_type.clone(), m.identity.clone()))
        .collect();
    let allow_dup_types: HashSet<&str> = mappings
        .iter()
        .filter(|m| m.allow_duplicates)
        .map(|m| m.physical_type.as_str())
        .collect();
    snapshot
        .containers
        .iter()
        .filter_map(|c| {
            let phys = physical_type(&src.name, &c.name);
            let cols = match published.get(&phys) {
                Some(cols) => cols.clone(),
                None if src.kind == SourceKind::Neo4j => return None,
                None if allow_dup_types.contains(phys.as_str()) => return None,
                None => aikoql_ingestion::declared_identity(c),
            };
            (!cols.is_empty()).then(|| (c.name.clone(), cols))
        })
        .collect()
}

/// The mappings of the active ontology that read this source (by its configured name). One this
/// build cannot read is an error: its keys decide which row is which, so importing without them
/// would key rows another way.
fn active_mappings(
    k: &Kernel,
    src: &super::SourceConfig,
) -> Result<Vec<aikoql_kernel::MappingEntry>, String> {
    let Some((ko, _)) = crate::http::active_ontology_for(k, src.tenant.as_deref()) else {
        // no ontology at all: the source's own keys; ontologies with no readable active version: refused
        let subject = crate::Subject::with_roles("system", &["admin"]).internal();
        let held = k
            .scan_by_type(&subject, crate::ONTOLOGY_TYPE)
            .map_err(|e| e.to_string())?
            .iter()
            .any(|ko| ko.metadata.tenant == src.tenant);
        return if held {
            Err("the active ontology cannot be read (its activated version is missing); fix it before importing".into())
        } else {
            Ok(Vec::new())
        };
    };
    let def = aikoql_kernel::OntologyDef::from_property_map(&ko.properties).map_err(|e| {
        format!(
            "the active ontology {} cannot be read ({e}); fix it before importing",
            ko.koid.to_hex()
        )
    })?;
    Ok(def
        .mappings
        .into_iter()
        .filter(|m| m.source == src.name)
        .collect())
}

/// Target rows by their key column: `match key -> every live row with it`, and the printed
/// keys, to tell a reference of another type ("1" for the number 1) from one to no row.
#[derive(Default)]
struct TargetIndex {
    rows: std::collections::HashMap<String, Vec<KOID>>,
    printed: HashSet<String>,
}

fn target_index(k: &Kernel, tenant: Option<&str>, d: &LinkDef) -> TargetIndex {
    // the importer's own subject may not see another source's objects: read as the system
    let subject = crate::Subject::with_roles("system", &["admin"]).internal();
    let subject = match tenant {
        Some(t) => subject.in_tenant(t),
        None => subject,
    };
    let mut index = TargetIndex::default();
    for ko in k.scan_by_type(&subject, &d.target_type).unwrap_or_default() {
        if ko.metadata.tenant.as_deref() != tenant {
            continue;
        }
        if let Some(v) = ko
            .properties
            .get(&d.target_column)
            .filter(|v| !matches!(v, Value::Null))
        {
            index
                .rows
                .entry(crate::derived_ids::match_key(v))
                .or_default()
                .push(ko.koid);
            index.printed.insert(key_text(v));
        }
    }
    index
}

/// Give each object a relationship `d.name` to the one target row whose key equals its
/// column, compared with its type (a number equals the same number; text never equals a
/// number). A reference to no row (dangling), to a row only by how it prints
/// (type_mismatch), to a NULL (no_value) or to a value more than one row has (ambiguous)
/// gets no edge: an edge is never guessed. Edges are rebuilt from the fresh row each import,
/// so a changed reference moves its edge.
fn link_objects(objects: &mut [KnowledgeObject], d: &LinkDef, index: &TargetIndex) -> J {
    let (mut linked, mut dangling, mut ambiguous, mut no_value) = (0u64, 0u64, 0u64, 0u64);
    let mut type_mismatch = 0u64;
    // which rows are unresolved and why, a bounded sample: what the counts are made of
    let mut unresolved: Vec<J> = Vec::new();
    let mut note = |ko: &KnowledgeObject, v: Option<&Value>, reason: &str| {
        if unresolved.len() < UNRESOLVED_SAMPLE {
            unresolved.push(
                json!({"object": ko.koid.to_hex(), "value": v.map(key_text), "reason": reason}),
            );
        }
    };
    for ko in objects.iter_mut() {
        let Some(v) = ko
            .properties
            .get(&d.column)
            .filter(|v| !matches!(v, Value::Null))
        else {
            no_value += 1;
            note(ko, None, "no_value");
            continue;
        };
        match index
            .rows
            .get(&crate::derived_ids::match_key(v))
            .map(Vec::as_slice)
        {
            None | Some([]) if index.printed.contains(&key_text(v)) => {
                type_mismatch += 1;
                note(ko, Some(v), "type_mismatch");
            }
            None | Some([]) => {
                dangling += 1;
                note(ko, Some(v), "dangling");
            }
            Some([target]) => {
                let already = ko
                    .relationships
                    .iter()
                    .any(|r| r.rel_type == d.name && r.target == *target);
                if !already {
                    ko.relationships.push(RelationshipRef {
                        rel_type: d.name.clone(),
                        target: *target,
                        direction: Direction::Outbound,
                    });
                }
                linked += 1;
            }
            Some(_) => {
                ambiguous += 1;
                note(ko, Some(v), "ambiguous");
            }
        }
    }
    json!({"linked": linked, "dangling": dangling, "type_mismatch": type_mismatch,
           "ambiguous": ambiguous, "no_value": no_value, "unresolved": unresolved})
}

/// Unresolved references a link report lists by row (the counts cover all of them).
const UNRESOLVED_SAMPLE: usize = 20;
/// More referring rows than this for one link: report it rather than re-link them all at once.
const MAX_RELINK: usize = 200_000;

/// An object's edges in one order (type, then target), so the same edges are the same object.
fn sort_edges(ko: &mut KnowledgeObject) {
    ko.relationships
        .sort_by(|a, b| (&a.rel_type, a.target.0).cmp(&(&b.rel_type, b.target.0)));
}

/// Link again the rows, of any source in `tenant`, whose links point at a type this import
/// wrote (`written`): a reference that was dangling finds the row that arrived, and an edge
/// to a row that was retired or changed its key goes. Each row keeps its own tags and owner,
/// and a row whose edges come out the same is not written.
fn relink(
    k: &Kernel,
    run_id: &str,
    secrets: &[String],
    tenant: Option<&str>,
    written: &HashSet<String>,
) -> BTreeMap<String, BTreeMap<String, J>> {
    let mut report: BTreeMap<String, BTreeMap<String, J>> = BTreeMap::new();
    let Some(def) = crate::http::active_ontology_for(k, tenant)
        .and_then(|(ko, _)| aikoql_kernel::OntologyDef::from_property_map(&ko.properties).ok())
    else {
        return report;
    };
    let reader = Subject::with_roles("system", &["admin"]).internal();
    let reader = match tenant {
        Some(t) => reader.in_tenant(t),
        None => reader,
    };
    // Relinking updates dependent rows across engines (e.g. a SQLite target import
    // relinking Postgres rows), so it runs with the tenant-scoped internal admin subject
    // while keeping each row's owner and tags intact.
    let sink = ImportSink::importer(k, run_id.to_string(), reader.clone(), secrets.to_vec());
    for m in &def.mappings {
        for (idx, d) in m
            .links
            .iter()
            .filter(|d| written.contains(&d.target_type))
            .enumerate()
        {
            let entry = report.entry(m.physical_type.clone()).or_default();
            let mut rows: Vec<KnowledgeObject> = match k.scan_by_type(&reader, &m.physical_type) {
                Ok(rows) => rows
                    .into_iter()
                    .filter(|ko| {
                        ko.metadata.tenant.as_deref() == tenant
                            && ko.metadata.tags.iter().any(|t| t == "imported")
                    })
                    .collect(),
                Err(e) => {
                    entry.insert(d.name.clone(), json!({"error": e.to_string()}));
                    continue;
                }
            };
            if rows.len() > MAX_RELINK {
                entry.insert(
                    d.name.clone(),
                    json!({"relink_truncated": true, "rows": rows.len(), "max": MAX_RELINK}),
                );
                continue;
            }
            let index = target_index(k, tenant, d);
            for ko in &mut rows {
                ko.relationships.retain(|r| r.rel_type != d.name);
            }
            let mut stats = link_objects(&mut rows, d, &index);
            let dangling_n = stats.get("dangling").and_then(J::as_u64).unwrap_or(0);
            let policy = d
                .dangling_policy
                .as_deref()
                .or_else(|| {
                    def.relationship(&d.name, Some(&m.class))
                        .and_then(|r| r.dangling_policy.as_deref())
                })
                .or_else(|| {
                    def.relationship(&d.name, None)
                        .and_then(|r| r.dangling_policy.as_deref())
                });
            if dangling_n > 0 && policy == Some("reject") {
                stats["relinked"] = json!(0u64);
                stats["rejected_by_policy"] = json!(true);
                stats["error"] = json!(format!(
                    "link '{}' has {dangling_n} dangling reference(s) and dangling_policy is 'reject'",
                    d.name
                ));
                entry.insert(d.name.clone(), stats);
                continue;
            }
            let mut changed = 0u64;
            let linker_tag = format!("linker:{idx}:{}", d.name);
            for mut ko in rows {
                sort_edges(&mut ko);
                // written as an import writes it: what the kernel manages is the kernel's
                for key in Kernel::KERNEL_MANAGED_EXTENSIONS {
                    ko.extensions.remove(*key);
                }
                match sink.put(ko, &linker_tag, "links re-resolved") {
                    Ok(true) => changed += 1,
                    Ok(false) => {}
                    Err(e) => {
                        stats["error"] = json!(e.to_string());
                        break;
                    }
                }
            }
            stats["relinked"] = json!(changed);
            entry.insert(d.name.clone(), stats);
        }
    }
    report
}

/// A stable text for a key value (what identifies the row, not how it prints).
pub(super) fn key_text(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Bool(b) => b.to_string(),
        other => format!("{other:?}"),
    }
}

/// Rows of `source`'s `container` as that source's own objects: typed `<source>:<container>`, and
/// with ids scoped to the source, so a same-named container of another source (same table name,
/// same keys) is other objects. The scoping is a function of the id alone, so the edges and
/// `rel:*` targets a graph import set between this batch's objects move with them.
fn own(objects: &mut [KnowledgeObject], source: &str, container: &str) {
    let scoped = |id: KOID| identity_koid("source", source, &[id.to_hex()]);
    let ty = physical_type(source, container);
    for ko in objects.iter_mut() {
        ko.metadata.type_name.clone_from(&ty);
        ko.koid = scoped(ko.koid);
        for r in &mut ko.relationships {
            r.target = scoped(r.target);
        }
        for (key, v) in &mut ko.properties {
            let (true, Value::List(list)) = (key.starts_with("rel:"), v) else {
                continue;
            };
            for item in list.iter_mut() {
                if let Value::Map(m) = item {
                    if let Some(Value::Text(t)) = m.get_mut("target") {
                        if let Ok(id) = KOID::from_hex(t) {
                            *t = scoped(id).to_hex();
                        }
                    }
                }
            }
        }
    }
}

/// Point every edge (and the `rel:*` map that carries its properties) at the id the import gave
/// its target. An edge to a node the import does not write (its label was skipped) goes:
/// nothing may point at an object that was not imported.
fn retarget(objects: &mut [KnowledgeObject], moved: &HashMap<KOID, KOID>) {
    for ko in objects {
        ko.relationships.retain_mut(|r| match moved.get(&r.target) {
            Some(to) => {
                r.target = *to;
                true
            }
            None => false,
        });
        for (key, v) in &mut ko.properties {
            let (true, Value::List(list)) = (key.starts_with("rel:"), v) else {
                continue;
            };
            list.retain_mut(|item| {
                let Value::Map(m) = item else { return false };
                let Some(Value::Text(t)) = m.get_mut("target") else {
                    return false;
                };
                match KOID::from_hex(t).ok().and_then(|id| moved.get(&id)) {
                    Some(to) => {
                        *t = to.to_hex();
                        true
                    }
                    None => false,
                }
            });
        }
    }
}

/// Every object's id is scoped to its tenant (the same table imported into two tenants must
/// give two independent sets of objects), and an object that was retired and now returns gets
/// a fresh generation of its id. The global scope keeps the ids it has always had.
fn scope_koids(k: &Kernel, tenant: Option<&str>, objects: &mut [KnowledgeObject]) {
    for ko in objects {
        let base = match tenant {
            Some(t) => identity_koid("tenant", t, &[ko.koid.to_hex()]),
            None => ko.koid,
        };
        ko.koid = live_koid(k, |g| {
            if g == 0 {
                base
            } else {
                identity_koid("revived", &base.to_hex(), &[g.to_string()])
            }
        });
    }
}

/// Give every object the identity its key columns say it has. A key that does not
/// identify is refused whole - collapsing two rows into one object would lose data
/// without a word - so the caller writes nothing for the container.
fn rekey(
    objects: &mut [KnowledgeObject],
    source: &str,
    container: &str,
    cols: &[String],
) -> Result<(), String> {
    let mut seen: HashSet<KOID> = HashSet::new();
    for ko in objects.iter_mut() {
        let mut parts = Vec::with_capacity(cols.len());
        for c in cols {
            match ko.properties.get(c) {
                None | Some(Value::Null) => {
                    return Err(format!("a row has no value for the identity column {c}"))
                }
                Some(v) => parts.push(crate::derived_ids::identity_part(v)),
            }
        }
        let koid = identity_koid(source, container, &parts);
        if !seen.insert(koid) {
            return Err(format!(
                "the identity key ({}) is not unique: more than one row has {}",
                cols.join(", "),
                parts.join(", ")
            ));
        }
        ko.koid = koid;
    }
    Ok(())
}

/// A provider must not return two rows with the same KOID unless the source
/// itself declares them the same entity. Refuse the container loudly rather
/// than letting the importer silently overwrite one row with another.
fn require_unique_row_ids(objects: &[KnowledgeObject], container: &str) -> Result<(), String> {
    let mut seen: HashSet<KOID> = HashSet::with_capacity(objects.len());
    for ko in objects {
        if !seen.insert(ko.koid) {
            return Err(format!(
                "container '{container}' has more than one row with the same identity ({}); \
                 declare an identity key or use a source row id",
                ko.koid.to_hex()
            ));
        }
    }
    Ok(())
}

/// Assign every keyless row a collision-free content identity derived from its
/// sorted `(column, typed_value)` pairs via length-prefixed SHA-256. Distinct rows
/// never collide on delimiters (`|`), types (`1` vs `"1"`), NULL vs `"NULL"`, or
/// occurrence-suffix injection (`\u{1f}2`).
fn content_key_objects(objects: &mut [KnowledgeObject], source: &str, container: &str) {
    for ko in objects.iter_mut() {
        let mut parts = Vec::with_capacity(ko.properties.len() * 2);
        for (col, val) in &ko.properties {
            parts.push(col.clone());
            parts.push(crate::derived_ids::identity_part(val));
        }
        ko.koid = identity_koid(source, container, &parts);
    }
}

/// AIKOQL P1-4: an event container (`allow_duplicates`) treats rows with the same
/// content identity as distinct occurrences. The first keeps its content-hash id;
/// each duplicate gets a surrogate id derived from that id and its occurrence
/// index as separate length-prefixed fields, so a stable source order re-imports
/// to the same set of events without suffix-injection collisions.
fn occurrence_ids(objects: &mut [KnowledgeObject], source: &str, container: &str) {
    let mut seen: HashMap<KOID, usize> = HashMap::with_capacity(objects.len());
    for ko in objects.iter_mut() {
        let n = seen.entry(ko.koid).or_insert(0);
        if *n > 0 {
            ko.koid = identity_koid(source, container, &[ko.koid.to_hex(), (*n).to_string()]);
        }
        *n += 1;
    }
}

/// `POST /api/v1/sources/import {source, containers, tenant?}`.
pub(crate) fn tool_sources_import(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let result = run(k, args);
    match &result {
        Ok(r) => audit(
            db_path,
            args,
            "imported",
            &format!(
                "source={} containers={} truncated={}",
                args.get("source").and_then(|s| s.as_str()).unwrap_or(""),
                r["imported"]
                    .as_object()
                    .map(|m| m.keys().cloned().collect::<Vec<_>>().join(","))
                    .unwrap_or_default(),
                r["truncated"]
            ),
        ),
        Err(e) => audit(
            db_path,
            args,
            "error",
            &format!("import reason={}", e.chars().take(60).collect::<String>()),
        ),
    }
    result
}

fn run(k: &Kernel, args: &J) -> Result<J, String> {
    let import_started = std::time::Instant::now();
    let o = args_obj(args)?;
    let name = name_arg(o.get("source"), "source")?;
    let tenant = tenant_arg(o)?;
    let containers: Vec<String> = match o.get("containers") {
        Some(J::Array(a)) if !a.is_empty() && a.len() <= 100 => a
            .iter()
            .map(|v| match v {
                J::String(s) if !s.is_empty() && s.chars().count() <= 1_000 => Ok(s.clone()),
                _ => Err(format!(
                    "{INVALID}containers must be strings of 1-1000 characters"
                )),
            })
            .collect::<Result<_, _>>()?,
        _ => {
            return Err(format!(
                "{INVALID}containers must be a list of 1-100 container names"
            ))
        }
    };
    let mut seen_containers: HashSet<&str> = HashSet::with_capacity(containers.len());
    for c in &containers {
        if !seen_containers.insert(c.as_str()) {
            let shown: String = c.chars().take(40).flat_map(char::escape_debug).collect();
            return Err(format!("{INVALID}duplicate container '{shown}'"));
        }
    }
    let src = find_source(k, &name, tenant.as_deref())?;
    let importer = match src.kind {
        SourceKind::Sqlite => "sqlite-importer",
        SourceKind::Postgres => "pg-importer",
        SourceKind::Mongodb => "mongo-importer",
        SourceKind::Neo4j => "neo4j-importer",
        SourceKind::Clickhouse => "clickhouse-importer",
    };
    let snapshot = store::latest_snapshot(k, &src)?
        .ok_or_else(|| format!("source {name} has {NO_SCHEMA} - discover it first"))?;
    let known: HashSet<&str> = snapshot
        .containers
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    for c in &containers {
        if !known.contains(c.as_str()) {
            let shown: String = c.chars().take(40).flat_map(char::escape_debug).collect();
            return Err(format!(
                "{INVALID}unknown container '{shown}' - discover the source first"
            ));
        }
    }
    let mappings = active_mappings(k, &src)?;
    let keys = identity_keys(&src, &snapshot, &mappings);
    // P1-2: effective dangling_policy per (container, link_name) — link overrides relationship.
    let active_rels: BTreeMap<(String, Option<String>), Option<String>> =
        crate::http::active_ontology_for(k, src.tenant.as_deref())
            .and_then(|(ko, _)| aikoql_kernel::OntologyDef::from_property_map(&ko.properties).ok())
            .map(|def| {
                def.relationships
                    .into_iter()
                    .map(|(key, r)| (key, r.dangling_policy))
                    .collect()
            })
            .unwrap_or_default();
    let mut dangling_policies: BTreeMap<(String, String), String> = BTreeMap::new();
    for m in &mappings {
        if let Some(c) = m.physical_type.strip_prefix(&format!("{}:", src.name)) {
            for l in &m.links {
                let policy = l
                    .dangling_policy
                    .clone()
                    .or_else(|| {
                        active_rels
                            .get(&(l.name.clone(), Some(m.class.clone())))
                            .and_then(Clone::clone)
                    })
                    .or_else(|| {
                        active_rels
                            .get(&(l.name.clone(), None))
                            .and_then(Clone::clone)
                    });
                if let Some(p) = policy {
                    dangling_policies.insert((c.to_string(), l.name.clone()), p);
                }
            }
        }
    }
    // P1-5: effective classification hint per container (mapping overrides class).
    let class_classifications: BTreeMap<String, String> =
        crate::http::active_ontology_for(k, src.tenant.as_deref())
            .and_then(|(ko, _)| aikoql_kernel::OntologyDef::from_property_map(&ko.properties).ok())
            .map(|def| {
                def.classes
                    .into_iter()
                    .filter_map(|(n, c)| c.classification.map(|cl| (n, cl)))
                    .collect()
            })
            .unwrap_or_default();
    let classifications: BTreeMap<String, String> = mappings
        .iter()
        .filter_map(|m| {
            let c = m.physical_type.strip_prefix(&format!("{}:", src.name))?;
            let cl = m
                .classification
                .clone()
                .or_else(|| class_classifications.get(&m.class).cloned())?;
            Some((c.to_string(), cl))
        })
        .collect();
    // P1-4: a container declared `allow_duplicates` holds events, so duplicate
    // content imports as distinct occurrences rather than being refused.
    let allow_duplicates: BTreeMap<String, bool> = mappings
        .iter()
        .filter_map(|m| {
            let c = m.physical_type.strip_prefix(&format!("{}:", src.name))?;
            Some((c.to_string(), m.allow_duplicates))
        })
        .collect();
    let mut links: BTreeMap<String, Vec<LinkDef>> = BTreeMap::new();
    for m in mappings {
        let container = m
            .physical_type
            .strip_prefix(&format!("{}:", src.name))
            .map(str::to_string);
        if let (Some(c), false) = (container, m.links.is_empty()) {
            links.insert(c, m.links);
        }
    }
    let mut link_report: BTreeMap<String, BTreeMap<String, J>> = BTreeMap::new();
    let conn = src.connection()?;
    let mut subject = Subject::new(importer).internal();
    if let Some(t) = &src.tenant {
        subject = subject.in_tenant(t);
    }
    let run_id = fresh_run_id();
    let sink = ImportSink::importer(k, run_id.clone(), subject.clone(), vec![conn.clone()]);
    let tag = format!("src:{}", src.name);
    let (mut imported, mut unchanged) = (BTreeMap::new(), BTreeMap::new());
    let (mut deduplicated, mut rejected): (BTreeMap<String, u64>, BTreeMap<String, u64>) =
        (BTreeMap::new(), BTreeMap::new());
    let (mut truncated, mut skipped) = (Vec::new(), Vec::new());
    let mut pruned: BTreeMap<String, usize> = BTreeMap::new();
    let mut refused: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let skip = |c: &str, why: String| json!({"container": c, "reason": why});

    // Objects are keyed by (container, primary key): never overwrite another source's.
    // Scan as the tenant-scoped internal admin so objects owned by other principals
    // or other engine importers are still caught by the foreign-object guard.
    let guard_reader = {
        let s = Subject::with_roles("system", &["admin"]).internal();
        match &src.tenant {
            Some(t) => s.in_tenant(t.clone()),
            None => s,
        }
    };
    let mut active: Vec<&String> = Vec::new();
    for c in &containers {
        let foreign = k
            .scan_by_type(&guard_reader, &physical_type(&src.name, c))
            .map_err(|e| e.to_string())?
            .iter()
            .any(|ko| {
                ko.metadata.tenant.as_deref() == src.tenant.as_deref()
                    && !ko.metadata.tags.contains(&tag)
            });
        if foreign {
            skipped.push(skip(
                c,
                "this type already holds objects from another source (or a CLI import); not overwritten".into(),
            ));
        } else {
            active.push(c);
        }
    }
    let (database, ms, cap) = (
        src.database.clone().unwrap_or_default(),
        src.timeout_secs.saturating_mul(1000),
        src.import_max_rows,
    );
    // an import may legitimately run long, but not forever: a generous deadline
    let deadline = std::time::Duration::from_millis(ms.saturating_mul(20).clamp(60_000, 600_000));
    // a graph is read as a whole: relationships need every selected label's nodes
    let mut graph: Option<Result<BTreeMap<String, FetchedNeo4j>, String>> = None;
    if src.kind == SourceKind::Neo4j && !active.is_empty() {
        let labels: Vec<String> = active.iter().map(|c| (*c).clone()).collect();
        let selected: HashSet<&str> = labels.iter().map(String::as_str).collect();
        let rel_types: Vec<String> = snapshot
            .references
            .iter()
            .filter(|r| {
                selected.contains(r.from_container.as_str())
                    && selected.contains(r.to_container.as_str())
            })
            .filter_map(|r| r.name.clone())
            .collect();
        let (conn_g, tenant_g) = (conn.clone(), src.tenant.clone());
        graph = Some(GATE.run(deadline, move || {
            fetch_neo4j(&conn_g, ms, &labels, &rel_types, tenant_g.as_deref(), cap)
        }));
    }
    // a graph's rows are written once every label has its final ids: an edge to another label
    // follows its target to the id the import gave it (key, tenant, returning generation)
    let mut ready: Vec<(&String, Vec<KnowledgeObject>, bool, bool, u64)> = Vec::new();
    let mut moved: HashMap<KOID, KOID> = HashMap::new();
    struct StoreErr {
        reason: String,
        wrote: u64,
        same: u64,
        held: u64,
    }
    let store = |objects: Vec<KnowledgeObject>, c: &str, prune: bool| -> Result<_, StoreErr> {
        let present: HashSet<KOID> = objects.iter().map(|o| o.koid).collect();
        let (mut wrote, mut same) = (0u64, 0u64);
        let held_before = sink.held().len();
        for mut ko in objects {
            ko.metadata.tags.push(tag.clone());
            // P1-5: allow least-privilege reads (reader/viewer) within the object's tenant;
            // tenant confinement and deployed Deny/PropertyMask policies still apply first.
            let has_read_all = ko.security.acl.iter().any(|e| {
                e.principal == "*"
                    && e.action == aikoql_kernel::Action::Read
                    && e.effect == aikoql_kernel::Effect::Allow
            });
            if !has_read_all {
                ko.security.acl.push(aikoql_kernel::AclEntry {
                    principal: "*".into(),
                    action: aikoql_kernel::Action::Read,
                    effect: aikoql_kernel::Effect::Allow,
                });
            }
            if let Some(cl) = classifications.get(c) {
                ko.security.classification = Some(cl.clone());
            }
            sort_edges(&mut ko);
            match sink.put(ko, importer, "imported by source discovery") {
                Ok(true) => wrote += 1,
                Ok(false) => same += 1,
                Err(e) => {
                    let e = scrub(&e.to_string(), &conn);
                    let held = (sink.held().len() - held_before) as u64;
                    let reason = format!("failed after {} rows: {e}", wrote + same);
                    return Err(StoreErr {
                        reason,
                        wrote,
                        same: same.saturating_sub(held),
                        held,
                    });
                }
            }
        }
        // a complete import of a keyed container is the whole picture of the source:
        // what is no longer there is retired (this also retires the content-keyed
        // twins an earlier import left behind)
        let gone = if prune {
            let n = sink
                .prune_missing(&physical_type(&src.name, c), &present)
                .map_err(|e| {
                    let held = (sink.held().len() - held_before) as u64;
                    StoreErr {
                        reason: format!(
                            "could not retire vanished rows: {}",
                            scrub(&e.to_string(), &conn)
                        ),
                        wrote,
                        same: same.saturating_sub(held),
                        held,
                    }
                })?;
            Some(n)
        } else {
            None
        };
        // a held row (its id holds an object this import did not write) is refused alone
        let held: Vec<String> = sink.held()[held_before..]
            .iter()
            .map(|k| k.to_hex())
            .collect();
        Ok((wrote, same - held.len() as u64, gone, held))
    };
    let mut done = Vec::new();
    for c in active {
        let fetched = match (&mut graph, src.kind) {
            (Some(Ok(by_label)), _) => Ok(by_label.remove(c).unwrap_or_default()),
            (Some(Err(e)), _) => Err(e.clone()),
            (None, kind) => {
                let (conn_c, container, tenant_c) = (conn.clone(), c.clone(), src.tenant.clone());
                let database = database.clone();
                GATE.run(deadline, move || {
                    fetch(
                        kind,
                        &conn_c,
                        &database,
                        ms,
                        &container,
                        tenant_c.as_deref(),
                        cap,
                        // stop on our own just before the gate gives up, so the thread returns
                        deadline.saturating_sub(std::time::Duration::from_secs(1)),
                    )
                    .map(|(objs, cut)| (objs, cut, 0u64))
                })
            }
        };
        let (mut objects, cut, deduped) = match fetched {
            Ok(v) => v,
            Err(e) => {
                skipped.push(skip(c, scrub(&e, &conn)));
                continue;
            }
        };
        own(&mut objects, &src.name, c);
        let before: Vec<KOID> = objects.iter().map(|o| o.koid).collect();
        let allow_dups = allow_duplicates.get(c.as_str()).copied().unwrap_or(false);
        // an identity key the owner declared decides what "the same row" means
        let keyed = keys.get(c.as_str());
        if let Some(cols) = keyed {
            if let Err(why) = rekey(&mut objects, &src.name, c, cols) {
                deduplicated.insert(c.clone(), deduped);
                rejected.insert(c.clone(), objects.len() as u64);
                skipped.push(skip(c, why));
                continue;
            }
        } else {
            if src.kind != SourceKind::Neo4j {
                content_key_objects(&mut objects, &src.name, c);
            }
            if let Err(why) = require_unique_row_ids(&objects, c) {
                if allow_dups {
                    // P1-4: an event container — identical content is distinct occurrences.
                    occurrence_ids(&mut objects, &src.name, c);
                } else {
                    deduplicated.insert(c.clone(), deduped);
                    rejected.insert(c.clone(), objects.len() as u64);
                    skipped.push(skip(c, why));
                    continue;
                }
            }
        }
        scope_koids(k, src.tenant.as_deref(), &mut objects);
        let prune = (keyed.is_some() || allow_dups) && !cut;
        if graph.is_some() {
            moved.extend(before.into_iter().zip(objects.iter().map(|o| o.koid)));
            ready.push((c, objects, cut, prune, deduped));
        } else {
            // relationships the ontology declares by column values
            let mut dangling_rejected: Option<String> = None;
            if let Some(defs) = links.get(c.as_str()) {
                for d in defs {
                    let index = target_index(k, src.tenant.as_deref(), d);
                    let stats = link_objects(&mut objects, d, &index);
                    let dangling_n = stats.get("dangling").and_then(J::as_u64).unwrap_or(0);
                    link_report
                        .entry(c.clone())
                        .or_default()
                        .insert(d.name.clone(), stats);
                    if dangling_n > 0
                        && dangling_policies
                            .get(&(c.clone(), d.name.clone()))
                            .is_some_and(|p| p == "reject")
                    {
                        dangling_rejected = Some(format!(
                            "link '{}' has {dangling_n} dangling reference(s) and dangling_policy is 'reject'",
                            d.name
                        ));
                    }
                }
            }
            if let Some(why) = dangling_rejected {
                deduplicated.insert(c.clone(), deduped);
                rejected.insert(c.clone(), objects.len() as u64);
                skipped.push(skip(c, why));
                continue;
            }
            done.push((c, store(objects, c, prune), cut, deduped));
        }
    }
    for (c, mut objects, cut, prune, deduped) in ready {
        retarget(&mut objects, &moved);
        // Attach declared ontology links after retarget() so cross-source targets
        // are not stripped by retarget's current-batch `moved` filter.
        let mut dangling_rejected: Option<String> = None;
        if let Some(defs) = links.get(c.as_str()) {
            for d in defs {
                let index = target_index(k, src.tenant.as_deref(), d);
                let stats = link_objects(&mut objects, d, &index);
                let dangling_n = stats.get("dangling").and_then(J::as_u64).unwrap_or(0);
                link_report
                    .entry(c.clone())
                    .or_default()
                    .insert(d.name.clone(), stats);
                if dangling_n > 0
                    && dangling_policies
                        .get(&(c.clone(), d.name.clone()))
                        .is_some_and(|p| p == "reject")
                {
                    dangling_rejected = Some(format!(
                        "link '{}' has {dangling_n} dangling reference(s) and dangling_policy is 'reject'",
                        d.name
                    ));
                }
            }
        }
        if let Some(why) = dangling_rejected {
            deduplicated.insert(c.clone(), deduped);
            rejected.insert(c.clone(), objects.len() as u64);
            skipped.push(skip(c, why));
            continue;
        }
        done.push((c, store(objects, c, prune), cut, deduped));
    }
    let mut partial_failures: Vec<J> = Vec::new();
    for (c, outcome, cut, deduped) in done {
        match outcome {
            Err(StoreErr {
                reason,
                wrote,
                same,
                held,
            }) => {
                // P1-6 / RT-P14-12 / CON-005: never lose counts committed before a mid-container failure.
                if wrote > 0 || same > 0 {
                    imported.insert(c.clone(), wrote);
                    unchanged.insert(c.clone(), same);
                }
                if held > 0 {
                    rejected.insert(c.clone(), held);
                }
                if cut {
                    truncated.push(c.clone());
                }
                deduplicated.insert(c.clone(), deduped);
                partial_failures.push(json!({
                    "container": c,
                    "reason": reason,
                    "committed_before_failure": wrote,
                    "unchanged_before_failure": same,
                    "held_before_failure": held,
                }));
                skipped.push(skip(c, reason));
            }
            Ok((wrote, same, gone, held)) => {
                let held_count = held.len() as u64;
                if let Some(n) = gone {
                    pruned.insert(c.clone(), n);
                }
                if !held.is_empty() {
                    refused.insert(c.clone(), held);
                }
                imported.insert(c.clone(), wrote);
                unchanged.insert(c.clone(), same);
                deduplicated.insert(c.clone(), deduped);
                rejected.insert(c.clone(), held_count);
                if cut {
                    truncated.push(c.clone());
                }
            }
        }
    }
    // rows (of any source) that refer to what this import wrote are linked again, so the order
    // containers are imported in does not change the graph
    let written: HashSet<String> = imported
        .keys()
        .map(|c| physical_type(&src.name, c))
        .collect();
    let relinked = relink(
        k,
        &run_id,
        std::slice::from_ref(&conn),
        src.tenant.as_deref(),
        &written,
    );
    // P1-1: record per-container freshness so a later query or describe_class can name the
    // last import run, whether it was truncated, and when — never silently re-derived.
    let as_of_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let freshness_subject = {
        let s = Subject::with_roles("source-import", &["admin"]).internal();
        match &src.tenant {
            Some(t) => s.in_tenant(t.clone()),
            None => s,
        }
    };
    let mut recorded: Vec<String> = Vec::new();
    let mut seen: HashSet<&String> = HashSet::new();
    for c in imported.keys().chain(unchanged.keys()) {
        // a container is keyed in both `imported` and `unchanged`; record its freshness once.
        if !seen.insert(c) {
            continue;
        }
        let physical = physical_type(&src.name, c);
        let was_truncated = container_freshness(k, &freshness_subject, &src.name, &physical)
            .and_then(|f| f.get("truncated").and_then(J::as_bool))
            .unwrap_or(false);
        // an identical re-import changes nothing, so it must not move the journal: freshness
        // records the last change (writes, prunes, truncation, or clearing truncation).
        if imported.get(c).copied().unwrap_or(0) == 0
            && pruned.get(c).copied().unwrap_or(0) == 0
            && !truncated.contains(c)
            && !was_truncated
        {
            continue;
        }
        let physical = physical_type(&src.name, c);
        let mut props = BTreeMap::new();
        props.insert("source".to_string(), Value::Text(src.name.clone()));
        props.insert("physical_type".to_string(), Value::Text(physical.clone()));
        props.insert("run_id".to_string(), Value::Text(run_id.clone()));
        props.insert("truncated".to_string(), Value::Bool(truncated.contains(c)));
        props.insert(
            "imported".to_string(),
            Value::Int(imported.get(c).copied().unwrap_or(0) as i64),
        );
        props.insert(
            "unchanged".to_string(),
            Value::Int(unchanged.get(c).copied().unwrap_or(0) as i64),
        );
        props.insert("as_of_ms".to_string(), Value::Int(as_of_ms));
        k.write_source_freshness(&freshness_subject, &src.name, &physical, props)
            .map_err(|e| e.to_string())?;
        recorded.push(physical);
    }
    // P1-6: emit bounded Prometheus metrics for this import run.
    let total_imported: u64 = imported.values().sum();
    let total_unchanged: u64 = unchanged.values().sum();
    let total_pruned: u64 = pruned.values().map(|n| *n as u64).sum();
    let total_skipped: u64 = skipped.len() as u64;
    let total_deduped: u64 = deduplicated.values().sum();
    let total_rejected: u64 = rejected.values().sum();
    crate::observability::record_import_rows(
        total_imported,
        total_unchanged,
        total_pruned,
        total_skipped,
        total_deduped,
        total_rejected,
    );
    for (container, links_map) in &link_report {
        for stats in links_map.values() {
            crate::observability::record_import_links(
                stats.get("linked").and_then(J::as_u64).unwrap_or(0),
                stats.get("dangling").and_then(J::as_u64).unwrap_or(0),
                stats.get("ambiguous").and_then(J::as_u64).unwrap_or(0),
                stats.get("type_mismatch").and_then(J::as_u64).unwrap_or(0),
                stats.get("no_value").and_then(J::as_u64).unwrap_or(0),
            );
        }
        let _ = container;
    }
    let mut relink_had_issue = false;
    for (phys, links_map) in &relinked {
        let local_container = phys.strip_prefix(&format!("{}:", src.name));
        let already_counted = local_container.is_some_and(|c| link_report.contains_key(c));
        for stats in links_map.values() {
            if stats.get("error").is_some()
                || stats.get("rejected_by_policy") == Some(&json!(true))
                || stats.get("relink_truncated") == Some(&json!(true))
            {
                relink_had_issue = true;
            }
            if !already_counted {
                crate::observability::record_import_links(
                    stats.get("linked").and_then(J::as_u64).unwrap_or(0),
                    stats.get("dangling").and_then(J::as_u64).unwrap_or(0),
                    stats.get("ambiguous").and_then(J::as_u64).unwrap_or(0),
                    stats.get("type_mismatch").and_then(J::as_u64).unwrap_or(0),
                    stats.get("no_value").and_then(J::as_u64).unwrap_or(0),
                );
            }
        }
    }
    let elapsed = import_started.elapsed();
    let run_outcome = if skipped.is_empty() && !relink_had_issue {
        "ok"
    } else if total_imported > 0 || total_unchanged > 0 {
        "partial"
    } else {
        "failed"
    };
    crate::observability::record_import_run(run_outcome, elapsed);
    // P1-6: record a tenant-scoped incomplete connector_run marker on mid-container or relink issues.
    if !partial_failures.is_empty() || relink_had_issue {
        let summary = partial_failures
            .iter()
            .filter_map(|p| p["container"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let marker_koid = {
            use sha2::Digest;
            let mut h = sha2::Sha256::new();
            for part in [
                "connector_run",
                src.tenant.as_deref().unwrap_or(""),
                src.name.as_str(),
                run_id.as_str(),
            ] {
                h.update((part.len() as u64).to_be_bytes());
                h.update(part.as_bytes());
            }
            let digest = h.finalize();
            let mut id = [0u8; 16];
            id.copy_from_slice(&digest[..16]);
            KOID(id)
        };
        let mut props = BTreeMap::new();
        props.insert("source".to_string(), Value::Text(src.name.clone()));
        props.insert("run_id".to_string(), Value::Text(run_id.clone()));
        props.insert("status".to_string(), Value::Text("incomplete".to_string()));
        props.insert("failed_containers".to_string(), Value::Text(summary));
        props.insert("relink_issue".to_string(), Value::Bool(relink_had_issue));
        let marker = KnowledgeObject {
            koid: marker_koid,
            version: 0,
            commit_ts: 0,
            metadata: aikoql_kernel::Metadata {
                type_name: "aikoql:connector_run".to_string(),
                tenant: src.tenant.clone(),
                schema_version: 1,
                tags: vec!["connector".to_string(), "incomplete".to_string()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            event_refs: vec![],
            security: aikoql_kernel::SecurityDescriptor {
                owner: importer.to_string(),
                acl: vec![],
                classification: None,
            },
            lifecycle: aikoql_kernel::Lifecycle {
                state: aikoql_kernel::LifecycleState::Draft,
                origin: aikoql_kernel::Origin::Human,
            },
            extensions: aikoql_kernel::ExtensionMap::new(),
        };
        if let Err(e) = sink.put(marker, "connector-run-marker", "incomplete source import") {
            tracing::warn!(source = %src.name, run_id = %run_id, error = %e, "failed to write incomplete connector_run marker");
        }
    }
    let duration_ms = elapsed.as_millis() as u64;
    let warnings: Vec<String> = truncated
        .iter()
        .map(|c| {
            format!(
                "container '{c}' hit import_max_rows={cap} and was truncated; raise import_max_rows on source '{}' to import all rows",
                src.name
            )
        })
        .collect();
    Ok(json!({
        "run_id": run_id, "imported": imported, "unchanged": unchanged,
        "deduplicated": deduplicated, "rejected": rejected,
        "pruned": pruned, "links": link_report, "relinked": relinked,
        "truncated": truncated, "skipped": skipped, "held": refused,
        "import_max_rows": cap,
        "warnings": warnings,
        "freshness_recorded": recorded,
        "partial_failures": partial_failures,
        "duration_ms": duration_ms,
    }))
}

/// The last recorded freshness of `source.physical_type` in `subject`'s tenant, or `None`
/// (AIKOQL P1-1). Read by `describe_class` so an agent can see when a container was last
/// refreshed and whether that import was truncated — never silently re-derived.
pub(crate) fn container_freshness(
    k: &Kernel,
    subject: &Subject,
    source: &str,
    physical_type: &str,
) -> Option<J> {
    let koid = aikoql_kernel::knowledge::governance::source_freshness_koid(
        subject.tenant.as_deref(),
        source,
        physical_type,
    );
    let ko = k.get(subject, &koid).ok()?;
    Some(json!({
        "run_id": ko.properties.get("run_id").map(crate::helpers::value_to_json).unwrap_or(J::Null),
        "truncated": ko.properties.get("truncated").map(crate::helpers::value_to_json).unwrap_or(json!(false)),
        "imported": ko.properties.get("imported").map(crate::helpers::value_to_json).unwrap_or(J::Null),
        "unchanged": ko.properties.get("unchanged").map(crate::helpers::value_to_json).unwrap_or(J::Null),
        "as_of_ms": ko.properties.get("as_of_ms").map(crate::helpers::value_to_json).unwrap_or(J::Null),
    }))
}

/// Epoch milliseconds now, `0` when the clock is before the epoch (never in practice).
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Whether a recorded freshness is older than `ttl_secs` — a cached snapshot past
/// its TTL (AIKOQL P1-1). `None`/`0` TTL means "never expires", so this is `false`.
pub(crate) fn freshness_is_stale(freshness: &J, ttl_secs: Option<u64>, now: i64) -> bool {
    let Some(ttl) = ttl_secs.filter(|t| *t > 0) else {
        return false;
    };
    let Some(as_of) = freshness.get("as_of_ms").and_then(|v| v.as_i64()) else {
        return false;
    };
    now.saturating_sub(as_of) > (ttl as i64).saturating_mul(1000)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_deadline_counts_from_the_start_of_the_call_not_from_the_open() {
        use crate::sources::testkit::{make, tmp_db};
        let p = tmp_db("budget");
        make(
            &p,
            "CREATE TABLE seed (id INTEGER);
             CREATE VIEW v AS SELECT count(*) AS n FROM
               (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c) SELECT x FROM c);",
        );
        // a writer holds the file for 900ms: the open alone uses most of a 1.5s budget
        let writer = rusqlite::Connection::open(&p).unwrap();
        writer
            .execute_batch("BEGIN EXCLUSIVE; INSERT INTO seed VALUES (1);")
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(900));
            writer.execute_batch("COMMIT").unwrap();
        });
        let conn = p.to_str().unwrap().to_string();
        let started = std::time::Instant::now();
        let r = fetch(
            SourceKind::Sqlite,
            &conn,
            "",
            5_000,
            "v",
            None,
            10,
            std::time::Duration::from_millis(1500),
        );
        let took = started.elapsed();
        release.join().unwrap();
        assert!(r.is_err(), "a runaway read must fail");
        assert!(
            took < std::time::Duration::from_millis(2100),
            "the budget restarted after the open: the call took {took:?} against a 1.5s budget"
        );
    }

    #[test]
    fn a_hung_source_call_ends_and_frees_its_gate_slot() {
        use crate::sources::introspect::Gate;
        use crate::sources::testkit::{make, tmp_db};
        // a view whose every read runs forever: the source never answers
        let p = tmp_db("hang");
        make(
            &p,
            "CREATE TABLE seed (id INTEGER);
             CREATE VIEW v AS SELECT count(*) AS n FROM
               (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c) SELECT x FROM c);",
        );
        let gate = Gate::new(2);
        let conn = p.to_str().unwrap().to_string();
        let deadline = std::time::Duration::from_millis(400);
        let r = gate.run(std::time::Duration::from_millis(1500), move || {
            fetch(SourceKind::Sqlite, &conn, "", 300, "v", None, 10, deadline)
        });
        assert!(r.is_err(), "a hung source must fail the call");
        // the abandoned thread must actually end, not spin until the process dies
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while gate.stuck() > 0 && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(gate.stuck(), 0, "the gate slot was never freed");
    }

    use super::*;
    use crate::json;
    use crate::sources::service::tool_sources_discover;
    use crate::sources::testkit::*;
    use crate::sources::{with_test_sources, SourceConfig, SourceKind, INVALID, NO_SCHEMA};
    use aikoql_kernel::Value;

    fn run<R>(src: SourceConfig, db: &std::path::Path, f: impl FnOnce() -> R) -> R {
        let name = src.name.clone();
        with_test_sources(vec![src], vec![(name, conn(db))], f)
    }

    #[test]
    fn duplicate_row_identities_are_refused_not_collapsed() {
        use aikoql_kernel::knowledge::kom::*;
        fn ko(koid: KOID) -> KnowledgeObject {
            KnowledgeObject {
                koid,
                version: 0,
                commit_ts: 0,
                metadata: Metadata {
                    type_name: "notes".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                properties: PropertyMap::new(),
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: SecurityDescriptor {
                    owner: "importer".into(),
                    acl: vec![],
                    classification: None,
                },
                lifecycle: Lifecycle {
                    state: LifecycleState::Draft,
                    origin: Origin::Human,
                },
                extensions: ExtensionMap::new(),
            }
        }
        let err = require_unique_row_ids(&[ko(KOID([1u8; 16])), ko(KOID([1u8; 16]))], "notes")
            .unwrap_err();
        assert!(
            err.contains("more than one row") && err.contains("notes"),
            "{err}"
        );
        assert!(require_unique_row_ids(&[ko(KOID([2u8; 16]))], "notes").is_ok());
    }

    /// What the store holds, whatever a policy hides from callers.
    fn live(k: &Kernel, ty: &str, tenant: Option<&str>) -> Vec<aikoql_kernel::KnowledgeObject> {
        let s = crate::Subject::with_roles("test", &["admin"]).internal();
        let s = match tenant {
            Some(t) => s.in_tenant(t),
            None => s,
        };
        k.scan_by_type(&s, ty)
            .unwrap()
            .into_iter()
            .filter(|ko| ko.metadata.tenant.as_deref() == tenant)
            .collect()
    }

    fn head(k: &Kernel) -> u64 {
        k.journal_head().unwrap().0
    }

    fn items_db(tag: &str, rows: u32) -> std::path::PathBuf {
        let p = tmp_db(tag);
        let mut sql =
            String::from("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT); BEGIN;");
        for i in 1..=rows {
            sql.push_str(&format!("INSERT INTO items VALUES ({i}, 'item {i}');"));
        }
        sql.push_str("COMMIT;");
        make(&p, &sql);
        p
    }

    /// A keyless container (no primary key) with two identical rows and one distinct: an event
    /// table where the same inspection can recur with identical values.
    fn events_db(tag: &str) -> std::path::PathBuf {
        let p = tmp_db(tag);
        make(
            &p,
            "CREATE TABLE events (value TEXT);
             INSERT INTO events VALUES ('dup'), ('dup'), ('uniq');",
        );
        p
    }

    fn import(k: &Kernel, names: &[&str]) -> Result<J, String> {
        tool_sources_import(k, &json!({"source": "crm", "containers": names}), "x")
    }

    #[test]
    fn import_creates_objects_typed_by_the_physical_container_with_the_source_tag() {
        let (k, db) = (kernel(), crm_db("imp1"));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k, &["customers"]).unwrap();
            assert_eq!(r["imported"]["customers"], 1);
            assert_eq!(r["truncated"], json!([]));
            let kos = live(&k, "crm:customers", None);
            assert_eq!(kos.len(), 1);
            assert_eq!(
                kos[0].properties.get("email"),
                Some(&Value::Text("a@x.test".into()))
            );
            assert!(
                kos[0].metadata.tags.iter().any(|t| t == "src:crm"),
                "{:?}",
                kos[0].metadata.tags
            );
        });
    }

    /// Save and activate an ontology whose `crm:events` mapping holds events.
    fn save_event_ontology(k: &Kernel, allow_duplicates: bool) {
        crate::tools::tool_save_ontology(
            k,
            &json!({"subject": "admin", "roles": ["admin"], "definition": {
                "namespace": "global", "version": "1",
                "classes": [{"name": "Event", "properties": ["value"]}],
                "property_defs": [{"name": "value", "type": "Text"}],
                "mappings": [
                    {"source": "crm", "physical_type": "crm:events", "class": "Event",
                     "property_map": {}, "allow_duplicates": allow_duplicates},
                ],
            }}),
        )
        .expect("ontology");
    }

    #[test]
    fn identical_keyless_rows_import_as_distinct_events() {
        // P1-4: an event table (no primary key) whose two rows are identical still
        // imports three distinct objects — the SQLite provider assigns an occurrence
        // suffix to identical content, and the import never collapses them.
        let (k, db) = (kernel(), events_db("ev-dup"));
        run(sqlite_source("crm", None), &db, || {
            save_event_ontology(&k, true);
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k, &["events"]).unwrap();
            assert_eq!(r["imported"]["events"], 3, "{r}");
            assert_eq!(r["truncated"], json!([]), "{r}");
            let kos = live(&k, "crm:events", None);
            assert_eq!(kos.len(), 3, "two identical + one distinct event");
        });
    }

    #[test]
    fn occurrence_ids_assigns_distinct_surrogate_ids() {
        use aikoql_kernel::knowledge::kom::*;
        fn ko(koid: KOID) -> KnowledgeObject {
            KnowledgeObject {
                koid,
                version: 0,
                commit_ts: 0,
                metadata: Metadata {
                    type_name: "events".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                properties: PropertyMap::new(),
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: SecurityDescriptor {
                    owner: "importer".into(),
                    acl: vec![],
                    classification: None,
                },
                lifecycle: Lifecycle {
                    state: LifecycleState::Draft,
                    origin: Origin::Human,
                },
                extensions: ExtensionMap::new(),
            }
        }
        let shared = KOID([7u8; 16]);
        let mut objects = vec![ko(shared), ko(shared), ko(KOID([9u8; 16]))];
        occurrence_ids(&mut objects, "crm", "events");
        // the two identical rows get distinct ids; the distinct row keeps its own
        assert_eq!(
            objects[0].koid, shared,
            "first occurrence keeps the content id"
        );
        assert_ne!(objects[1].koid, shared, "duplicate gets a surrogate id");
        assert_ne!(objects[1].koid, objects[0].koid);
        assert_eq!(objects[2].koid, KOID([9u8; 16]));
    }

    #[test]
    fn import_reports_deduplicated_and_rejected_counts_honestly() {
        let (k, db) = (kernel(), items_db("p14b-counts", 3));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k, &["items"]).unwrap();
            assert_eq!(r["imported"]["items"], 3, "{r}");
            assert_eq!(r["unchanged"]["items"], 0, "{r}");
            assert_eq!(r["deduplicated"]["items"], 0, "{r}");
            assert_eq!(r["rejected"]["items"], 0, "{r}");
            let total = r["imported"]["items"].as_u64().unwrap()
                + r["unchanged"]["items"].as_u64().unwrap()
                + r["deduplicated"]["items"].as_u64().unwrap()
                + r["rejected"]["items"].as_u64().unwrap();
            assert_eq!(total, 3);

            // an unchanged re-import keeps deduplicated=0 and rejected=0
            let again = import(&k, &["items"]).unwrap();
            assert_eq!(again["imported"]["items"], 0, "{again}");
            assert_eq!(again["unchanged"]["items"], 3, "{again}");
            assert_eq!(again["deduplicated"]["items"], 0, "{again}");
            assert_eq!(again["rejected"]["items"], 0, "{again}");
        });

        // per-row rejection (held KOID): a non-imported object of another type holds item 1's id
        let (k2, db2) = (kernel(), items_db("p14b-held", 3));
        let blocker_id = identity_koid(
            "crm",
            "items",
            &[crate::derived_ids::identity_part(&Value::Int(1))],
        );
        let mut req = aikoql_kernel::RememberRequest::create(
            crate::Subject::with_roles("human", &["admin"]),
            aikoql_kernel::Metadata {
                type_name: "ManualNote".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.koid = Some(blocker_id);
        req.properties
            .insert("note".into(), Value::Text("keep me".into()));
        k2.remember(req).unwrap();
        run(sqlite_source("crm", None), &db2, || {
            tool_sources_discover(&k2, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k2, &["items"]).unwrap();
            assert_eq!(r["imported"]["items"], 2, "{r}");
            assert_eq!(r["unchanged"]["items"], 0, "{r}");
            assert_eq!(r["deduplicated"]["items"], 0, "{r}");
            assert_eq!(r["rejected"]["items"], 1, "{r}");
            assert_eq!(r["held"]["items"].as_array().map(Vec::len), Some(1), "{r}");

            let r2 = import(&k2, &["items"]).unwrap();
            assert_eq!(r2["imported"]["items"], 0, "{r2}");
            assert_eq!(r2["unchanged"]["items"], 2, "{r2}");
            assert_eq!(r2["deduplicated"]["items"], 0, "{r2}");
            assert_eq!(r2["rejected"]["items"], 1, "{r2}");
        });

        // container-level rejection: duplicate key and NULL key under a declared identity
        let (k3, db3) = (kernel(), tmp_db("p14b-rekey-reject"));
        make(
            &db3,
            "CREATE TABLE activity (visitor TEXT, visits INTEGER);
             INSERT INTO activity VALUES ('a', 1), ('a', 2);",
        );
        run(sqlite_source("crm", None), &db3, || {
            tool_sources_discover(&k3, &json!({"source": "crm"}), "x").unwrap();
            publish_with_identity(&k3, "crm.activity", &["visitor"]);
            let before = head(&k3);
            let r = import(&k3, &["activity"]).unwrap();
            assert_eq!(r["skipped"][0]["container"], "activity", "{r}");
            assert_eq!(r["rejected"]["activity"], 2, "{r}");
            assert_eq!(r["deduplicated"]["activity"], 0, "{r}");
            assert!(r["imported"].get("activity").is_none(), "{r}");
            assert_eq!(head(&k3), before, "a refused container writes nothing");

            make(
                &db3,
                "DELETE FROM activity; INSERT INTO activity VALUES (NULL, 3);",
            );
            let before2 = head(&k3);
            let r2 = import(&k3, &["activity"]).unwrap();
            assert_eq!(r2["skipped"][0]["container"], "activity", "{r2}");
            assert_eq!(r2["rejected"]["activity"], 1, "{r2}");
            assert_eq!(r2["deduplicated"]["activity"], 0, "{r2}");
            assert!(r2["imported"].get("activity").is_none(), "{r2}");
            assert_eq!(head(&k3), before2, "a refused container writes nothing");
        });
    }

    #[test]
    fn event_container_reimport_is_idempotent_and_prunes_deleted_occurrences() {
        let (k, db) = (kernel(), events_db("p14b-ev-prune"));
        run(sqlite_source("crm", None), &db, || {
            save_event_ontology(&k, true);
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r1 = import(&k, &["events"]).unwrap();
            assert_eq!(r1["imported"]["events"], 3, "{r1}");
            assert_eq!(r1["unchanged"]["events"], 0, "{r1}");
            assert_eq!(r1["deduplicated"]["events"], 0, "{r1}");
            assert_eq!(r1["rejected"]["events"], 0, "{r1}");
            assert_eq!(r1["pruned"]["events"], 0, "{r1}");
            assert_eq!(live(&k, "crm:events", None).len(), 3);

            // unchanged re-import moves nothing
            let before = head(&k);
            let r2 = import(&k, &["events"]).unwrap();
            assert_eq!(r2["imported"]["events"], 0, "{r2}");
            assert_eq!(r2["unchanged"]["events"], 3, "{r2}");
            assert_eq!(r2["deduplicated"]["events"], 0, "{r2}");
            assert_eq!(r2["rejected"]["events"], 0, "{r2}");
            assert_eq!(r2["pruned"]["events"], 0, "{r2}");
            assert_eq!(head(&k), before);

            // delete one duplicate occurrence: complete import prunes it
            make(
                &db,
                "DELETE FROM events WHERE rowid = (SELECT MIN(rowid) FROM events WHERE value = 'dup');",
            );
            let r3 = import(&k, &["events"]).unwrap();
            assert_eq!(r3["imported"]["events"], 0, "{r3}");
            assert_eq!(r3["unchanged"]["events"], 2, "{r3}");
            assert_eq!(r3["pruned"]["events"], 1, "{r3}");
            assert_eq!(r3["deduplicated"]["events"], 0, "{r3}");
            assert_eq!(r3["rejected"]["events"], 0, "{r3}");
            assert_eq!(live(&k, "crm:events", None).len(), 2);

            // re-insert the duplicate occurrence: imported as a new event, then idempotent
            make(&db, "INSERT INTO events VALUES ('dup');");
            let r4 = import(&k, &["events"]).unwrap();
            assert_eq!(r4["imported"]["events"], 1, "{r4}");
            assert_eq!(r4["unchanged"]["events"], 2, "{r4}");
            assert_eq!(r4["pruned"]["events"], 0, "{r4}");
            assert_eq!(live(&k, "crm:events", None).len(), 3);

            let before2 = head(&k);
            let r5 = import(&k, &["events"]).unwrap();
            assert_eq!(r5["imported"]["events"], 0, "{r5}");
            assert_eq!(r5["unchanged"]["events"], 3, "{r5}");
            assert_eq!(r5["pruned"]["events"], 0, "{r5}");
            assert_eq!(head(&k), before2);
        });

        // truncated event import must never prune
        let mut capped = sqlite_source("crm", None);
        capped.import_max_rows = 2;
        run(capped, &db, || {
            let r6 = import(&k, &["events"]).unwrap();
            assert_eq!(r6["truncated"], json!(["events"]), "{r6}");
            assert!(r6["pruned"].get("events").is_none(), "{r6}");
            assert_eq!(live(&k, "crm:events", None).len(), 3);
        });
    }

    #[test]
    fn relink_is_idempotent_with_relinked_zero_and_reports_all_failure_kinds() {
        let (k, db) = (kernel(), tmp_db("p14b-relink"));
        make(
            &db,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, code);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_ref);
             INSERT INTO customers VALUES (1, 10), (2, 'X'), (3, 'X');
             INSERT INTO orders VALUES (1, 10), (2, '10'), (3, 'X'), (4, 'nobody'), (5, NULL);",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let args = json!({"sources": ["crm"], "preview": true, "relationships":
                [{"name": "placed_by", "from": "crm.orders.customer_ref", "to": "crm.customers.code"}]});
            let p = crate::sources::ontology::tool_sources_ontology(&k, &args, "x").unwrap();
            let mut apply = args.clone();
            apply["preview"] = json!(false);
            apply["fingerprints"] = p["fingerprints"].clone();
            let saved = crate::sources::ontology::tool_sources_ontology(&k, &apply, "x").unwrap();
            assert_eq!(saved["saved"], true, "{saved}");

            import(&k, &["customers"]).unwrap();
            let r = import(&k, &["orders"]).unwrap();
            let stats = &r["links"]["orders"]["placed_by"];
            assert_eq!(stats["linked"], 1, "{r}");
            assert_eq!(stats["type_mismatch"], 1, "{r}");
            assert_eq!(stats["ambiguous"], 1, "{r}");
            assert_eq!(stats["dangling"], 1, "{r}");
            assert_eq!(stats["no_value"], 1, "{r}");
            assert_eq!(stats["unresolved"].as_array().map(Vec::len), Some(4), "{r}");

            // idempotent re-import of customers: relinked=0, same failure breakdown, journal unchanged
            let before = head(&k);
            let re = import(&k, &["customers"]).unwrap();
            assert_eq!(re["imported"]["customers"], 0, "{re}");
            assert_eq!(re["deduplicated"]["customers"], 0, "{re}");
            assert_eq!(re["rejected"]["customers"], 0, "{re}");
            let rs = &re["relinked"]["crm:orders"]["placed_by"];
            assert_eq!(rs["relinked"], 0, "{re}");
            assert_eq!(rs["linked"], 1, "{re}");
            assert_eq!(rs["type_mismatch"], 1, "{re}");
            assert_eq!(rs["ambiguous"], 1, "{re}");
            assert_eq!(rs["dangling"], 1, "{re}");
            assert_eq!(rs["no_value"], 1, "{re}");
            assert_eq!(rs["unresolved"].as_array().map(Vec::len), Some(4), "{re}");
            assert_eq!(
                head(&k),
                before,
                "an idempotent relink must not move the journal"
            );

            // add the missing target: exactly one order relinks
            make(&db, "INSERT INTO customers VALUES (4, 'nobody');");
            let r_add = import(&k, &["customers"]).unwrap();
            let rs_add = &r_add["relinked"]["crm:orders"]["placed_by"];
            assert_eq!(rs_add["relinked"], 1, "{r_add}");
            assert_eq!(rs_add["linked"], 2, "{r_add}");
            assert_eq!(rs_add["dangling"], 0, "{r_add}");

            // immediate re-import: relinked=0 again and journal unchanged
            let before2 = head(&k);
            let re2 = import(&k, &["customers"]).unwrap();
            let rs2 = &re2["relinked"]["crm:orders"]["placed_by"];
            assert_eq!(rs2["relinked"], 0, "{re2}");
            assert_eq!(rs2["linked"], 2, "{re2}");
            assert_eq!(rs2["dangling"], 0, "{re2}");
            assert_eq!(head(&k), before2);
        });
    }

    #[test]
    fn unresolved_link_sample_reports_tenant_scoped_live_koids() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = (kernel(), tmp_db("p14b-tenant-unresolved"));
        make(
            &db,
            "CREATE TABLE customers (id TEXT PRIMARY KEY, name TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_ref TEXT);
             INSERT INTO customers VALUES ('c1', 'Ann');
             INSERT INTO orders VALUES (1, 'nobody');",
        );
        with_test_sources(
            vec![sqlite_source("crm", Some("acme"))],
            vec![("crm".into(), conn(&db))],
            || {
                tool_sources_discover(&k, &json!({"source": "crm", "tenant": "acme"}), "x")
                    .unwrap();
                publish_with_link_in(&k, Some("acme"));
                tool_sources_import(
                    &k,
                    &json!({"source": "crm", "tenant": "acme", "containers": ["customers"]}),
                    "x",
                )
                .unwrap();
                let r_orders = tool_sources_import(
                    &k,
                    &json!({"source": "crm", "tenant": "acme", "containers": ["orders"]}),
                    "x",
                )
                .unwrap();
                let live_orders = live(&k, "crm:orders", Some("acme"));
                assert_eq!(live_orders.len(), 1);
                let live_hex = live_orders[0].koid.to_hex();
                assert_eq!(
                    r_orders["links"]["orders"]["placed_by"]["unresolved"][0]["object"],
                    json!(live_hex),
                    "{r_orders}"
                );
                let r_re = tool_sources_import(
                    &k,
                    &json!({"source": "crm", "tenant": "acme", "containers": ["customers"]}),
                    "x",
                )
                .unwrap();
                let rs = &r_re["relinked"]["crm:orders"]["placed_by"];
                assert_eq!(rs["relinked"], 0, "{r_re}");
                assert_eq!(rs["unresolved"][0]["object"], json!(live_hex), "{r_re}");
            },
        );
    }

    #[test]
    fn red_team_keyless_duplicates_refused_by_default_and_collision_free() {
        // RT-P14-01: allow_duplicates=false (and no ontology) must refuse identical keyless rows.
        let (k, db) = (kernel(), events_db("rt-p14-refuse"));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r_no_ont = import(&k, &["events"]).unwrap();
            assert_eq!(r_no_ont["skipped"][0]["container"], "events", "{r_no_ont}");
            assert_eq!(r_no_ont["rejected"]["events"], 3, "{r_no_ont}");
            assert_eq!(r_no_ont["deduplicated"]["events"], 0, "{r_no_ont}");
            assert!(live(&k, "crm:events", None).is_empty());

            save_event_ontology(&k, false);
            let r_false = import(&k, &["events"]).unwrap();
            assert_eq!(r_false["skipped"][0]["container"], "events", "{r_false}");
            assert_eq!(r_false["rejected"]["events"], 3, "{r_false}");
            assert_eq!(r_false["deduplicated"]["events"], 0, "{r_false}");
            assert!(live(&k, "crm:events", None).is_empty());
        });

        // RT-P14-08: delimiter, type, NULL, and occurrence-suffix injection traps must stay distinct
        // and deleting one row must never overwrite another row's KOID.
        let (k2, db2) = (kernel(), tmp_db("rt-p14-collisions"));
        make(
            &db2,
            "CREATE TABLE trap (a, b);
             INSERT INTO trap VALUES ('x|y', 'z'), ('x', 'y|z'), (1, 'a'), ('1', 'a'),
               (NULL, 'a'), ('NULL', 'a'), ('dup', 'dup'), ('dup', 'dup'),
               ('dup', 'dup' || char(31) || '2');",
        );
        run(sqlite_source("crm", None), &db2, || {
            crate::tools::tool_save_ontology(
                &k2,
                &json!({"subject": "admin", "roles": ["admin"], "definition": {
                    "namespace": "global", "version": "1",
                    "classes": [{"name": "Trap", "properties": ["a", "b"]}],
                    "property_defs": [
                        {"name": "a", "type": "Text"},
                        {"name": "b", "type": "Text"}
                    ],
                    "mappings": [
                        {"source": "crm", "physical_type": "crm:trap", "class": "Trap",
                         "property_map": {}, "allow_duplicates": true},
                    ],
                }}),
            )
            .expect("ontology");
            tool_sources_discover(&k2, &json!({"source": "crm"}), "x").unwrap();
            let r1 = import(&k2, &["trap"]).unwrap();
            assert_eq!(r1["imported"]["trap"], 9, "{r1}");
            assert_eq!(r1["rejected"]["trap"], 0, "{r1}");
            assert_eq!(live(&k2, "crm:trap", None).len(), 9);
            let koid_of = |a: &str, b: &str| {
                live(&k2, "crm:trap", None)
                    .into_iter()
                    .find(|ko| {
                        ko.properties.get("a") == Some(&Value::Text(a.into()))
                            && ko.properties.get("b") == Some(&Value::Text(b.into()))
                    })
                    .map(|ko| ko.koid)
                    .unwrap()
            };
            let xy_z_before = koid_of("x", "y|z");
            make(&db2, "DELETE FROM trap WHERE a = 'x|y' AND b = 'z';");
            let r2 = import(&k2, &["trap"]).unwrap();
            assert_eq!(r2["imported"]["trap"], 0, "{r2}");
            assert_eq!(r2["unchanged"]["trap"], 8, "{r2}");
            assert_eq!(r2["pruned"]["trap"], 1, "{r2}");
            assert_eq!(
                koid_of("x", "y|z"),
                xy_z_before,
                "deleting ('x|y', 'z') must not shift ('x', 'y|z')"
            );
        });
    }

    #[test]
    fn red_team_duplicate_container_names_are_refused() {
        let (k, db) = (kernel(), items_db("rt-p14-dup-containers", 3));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let before = head(&k);
            let err = import(&k, &["items", "items"]).unwrap_err();
            assert_eq!(crate::sources::status_for(&err), Some(400), "{err}");
            assert!(err.contains("duplicate container"), "{err}");
            assert_eq!(head(&k), before);
            assert!(live(&k, "crm:items", None).is_empty());
        });
    }

    #[test]
    fn red_team_cross_engine_relink_and_manual_objects_do_not_fail_or_abort() {
        let (k, db) = (kernel(), tmp_db("rt-p14-cross-engine"));
        make(
            &db,
            "CREATE TABLE customers (id TEXT PRIMARY KEY, name TEXT);
             INSERT INTO customers VALUES ('c1', 'Ann');",
        );
        run(sqlite_source("crm", None), &db, || {
            // Ontology maps pg:orders (owned by pg-importer) -> crm:customers (SQLite)
            crate::tools::tool_save_ontology(
                &k,
                &json!({"subject": "admin", "roles": ["admin"], "definition": {
                    "namespace": "global", "version": "1",
                    "classes": [
                        {"name": "Customer", "properties": ["id", "name"]},
                        {"name": "Order", "properties": ["id", "customer_ref"]}
                    ],
                    "property_defs": [
                        {"name": "id", "type": "Text"},
                        {"name": "name", "type": "Text"},
                        {"name": "customer_ref", "type": "Text"}
                    ],
                    "relationships": [
                        {"name": "placed_by", "domain": "Order", "range": "Customer"}
                    ],
                    "mappings": [
                        {"source": "crm", "physical_type": "crm:customers", "class": "Customer",
                         "identity": ["id"], "property_map": {}},
                        {"source": "pg", "physical_type": "pg:orders", "class": "Order",
                         "identity": ["id"], "property_map": {},
                         "links": [{"name": "placed_by", "column": "customer_ref",
                                    "target_source": "crm", "target_type": "crm:customers",
                                    "target_column": "id"}]}
                    ]
                }}),
            )
            .expect("ontology");

            // Seed an imported pg:orders object owned by pg-importer
            let pg_sink = ImportSink::importer(
                &k,
                "seed-pg".into(),
                Subject::new("pg-importer").internal(),
                vec![],
            );
            let mut order = KnowledgeObject::new(
                identity_koid(
                    "pg",
                    "orders",
                    &[crate::derived_ids::identity_part(&Value::Int(1))],
                ),
                aikoql_kernel::Metadata {
                    type_name: "pg:orders".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec!["imported".into(), "source:postgres".into(), "src:pg".into()],
                },
                aikoql_kernel::SecurityDescriptor {
                    owner: "pg-importer".into(),
                    acl: vec![],
                    classification: None,
                },
            );
            order.properties.insert("id".into(), Value::Int(1));
            order
                .properties
                .insert("customer_ref".into(), Value::Text("c1".into()));
            pg_sink.put(order, "pg-import", "seed").unwrap();

            // Seed a manual (non-imported) object of type pg:orders owned by alice
            let mut manual = aikoql_kernel::RememberRequest::create(
                Subject::new("alice"),
                aikoql_kernel::Metadata {
                    type_name: "pg:orders".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
            );
            manual.properties.insert("id".into(), Value::Int(999));
            manual
                .properties
                .insert("customer_ref".into(), Value::Text("c1".into()));
            let manual_koid = k.remember(manual).unwrap().koid;

            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k, &["customers"]).unwrap();
            let rs = &r["relinked"]["pg:orders"]["placed_by"];
            assert!(rs.get("error").is_none(), "{r}");
            assert_eq!(rs["relinked"], 1, "{r}");
            assert_eq!(rs["linked"], 1, "{r}");

            let orders = live(&k, "pg:orders", None);
            let pg_order = orders
                .iter()
                .find(|o| o.properties.get("id") == Some(&Value::Int(1)))
                .unwrap();
            assert_eq!(pg_order.security.owner, "pg-importer");
            assert_eq!(pg_order.relationships.len(), 1);
            assert_eq!(pg_order.relationships[0].rel_type, "placed_by");

            let alice_obj = orders.iter().find(|o| o.koid == manual_koid).unwrap();
            assert!(
                alice_obj.relationships.is_empty(),
                "manual object untouched"
            );

            let before = head(&k);
            let re = import(&k, &["customers"]).unwrap();
            assert_eq!(
                re["relinked"]["pg:orders"]["placed_by"]["relinked"], 0,
                "{re}"
            );
            assert_eq!(head(&k), before);
        });
    }

    #[test]
    fn red_team_multi_link_relink_in_single_import_does_not_conflict() {
        let (k, db) = (kernel(), tmp_db("rt-p14-multi-link"));
        make(
            &db,
            "CREATE TABLE users (id TEXT PRIMARY KEY, name TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, buyer TEXT, seller TEXT);
             INSERT INTO users VALUES ('u1', 'Ann'), ('u2', 'Bob');
             INSERT INTO orders VALUES (1, 'u1', 'u2');",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let args = json!({"sources": ["crm"], "preview": true, "relationships": [
                {"name": "buyer", "from": "crm.orders.buyer", "to": "crm.users.id"},
                {"name": "seller", "from": "crm.orders.seller", "to": "crm.users.id"}
            ]});
            let p = crate::sources::ontology::tool_sources_ontology(&k, &args, "x").unwrap();
            let mut apply = args.clone();
            apply["preview"] = json!(false);
            apply["fingerprints"] = p["fingerprints"].clone();
            crate::sources::ontology::tool_sources_ontology(&k, &apply, "x").unwrap();

            import(&k, &["orders"]).unwrap();
            let r = import(&k, &["users"]).unwrap();
            for rel in ["buyer", "seller"] {
                let rs = &r["relinked"]["crm:orders"][rel];
                assert!(rs.get("error").is_none(), "{rel}: {r}");
                assert_eq!(rs["relinked"], 1, "{rel}: {r}");
                assert_eq!(rs["linked"], 1, "{rel}: {r}");
            }
            let orders = live(&k, "crm:orders", None);
            assert_eq!(orders[0].relationships.len(), 2, "{orders:?}");

            let before = head(&k);
            let re = import(&k, &["users"]).unwrap();
            for rel in ["buyer", "seller"] {
                assert_eq!(
                    re["relinked"]["crm:orders"][rel]["relinked"], 0,
                    "{rel}: {re}"
                );
            }
            assert_eq!(head(&k), before);
        });
    }

    #[test]
    fn red_team_freshness_updates_on_prune_and_truncation_clear() {
        let (k, db) = (kernel(), items_db("rt-p14-freshness", 3));
        let admin = Subject::with_roles("admin", &["admin"]).internal();
        let mut capped = sqlite_source("crm", None);
        capped.import_max_rows = 2;
        run(capped, &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r1 = import(&k, &["items"]).unwrap();
            assert_eq!(r1["truncated"], json!(["items"]), "{r1}");
            assert_eq!(r1["import_max_rows"], json!(2), "{r1}");
            assert!(
                r1["warnings"]
                    .as_array()
                    .is_some_and(|w| w.len() == 1
                        && w[0].as_str().unwrap_or("").contains("import_max_rows=2")),
                "expected truncation warning, got: {r1}"
            );
            let f1 = container_freshness(&k, &admin, "crm", "crm:items").unwrap();
            assert_eq!(f1["truncated"], json!(true), "{f1}");
        });

        // Delete 1 row so 2 remain; re-import is complete with imported=0, unchanged=2.
        // Freshness MUST clear truncated=false even though imported=0.
        make(&db, "DELETE FROM items WHERE id = 3;");
        run(sqlite_source("crm", None), &db, || {
            let r2 = import(&k, &["items"]).unwrap();
            assert_eq!(r2["imported"]["items"], 0, "{r2}");
            assert_eq!(r2["truncated"], json!([]), "{r2}");
            assert_eq!(r2["warnings"], json!([]), "{r2}");
            assert_eq!(r2["freshness_recorded"], json!(["crm:items"]), "{r2}");
            let f2 = container_freshness(&k, &admin, "crm", "crm:items").unwrap();
            assert_eq!(f2["truncated"], json!(false), "{f2}");
            let run2 = f2["run_id"].clone();

            // Delete 1 more row (imported=0, pruned=1): freshness MUST update run_id.
            make(&db, "DELETE FROM items WHERE id = 2;");
            let r3 = import(&k, &["items"]).unwrap();
            assert_eq!(r3["imported"]["items"], 0, "{r3}");
            assert_eq!(r3["pruned"]["items"], 1, "{r3}");
            assert_eq!(r3["freshness_recorded"], json!(["crm:items"]), "{r3}");
            let f3 = container_freshness(&k, &admin, "crm", "crm:items").unwrap();
            assert_ne!(f3["run_id"], run2, "{f3}");
        });
    }

    #[test]
    fn red_team_foreign_guard_catches_other_principals_objects() {
        let (k, db) = (kernel(), crm_db("rt-p14-foreign-guard"));
        let mut req = aikoql_kernel::RememberRequest::create(
            Subject::new("alice"),
            aikoql_kernel::Metadata {
                type_name: "crm:customers".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("note".into(), Value::Text("alice owns this".into()));
        k.remember(req).unwrap();

        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let before = head(&k);
            let r = import(&k, &["customers"]).unwrap();
            assert_eq!(r["skipped"][0]["container"], "customers", "{r}");
            assert!(r["imported"].get("customers").is_none(), "{r}");
            assert_eq!(head(&k), before);
        });
    }

    #[test]
    fn p15_reader_reads_imported_rows_and_classification_updates_on_reimport() {
        let (k, db) = (kernel(), items_db("p15-reader-acl", 2));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r1 = import(&k, &["items"]).unwrap();
            assert_eq!(r1["imported"]["items"], 2, "{r1}");

            // Least-privilege reader sees all imported rows (no admin required)
            let reader = Subject::with_roles("bob", &["reader"]);
            let rows = k.scan_by_type(&reader, "crm:items").unwrap();
            assert_eq!(rows.len(), 2, "reader must read imported rows");
            assert!(rows[0].security.classification.is_none());

            // Publish ontology adding classification="restricted"; re-import unchanged rows
            // MUST update security.classification in place (RT-P15-04).
            crate::tools::tool_save_ontology(
                &k,
                &json!({"subject": "admin", "roles": ["admin"], "definition": {
                    "namespace": "global", "version": "1",
                    "classes": [{"name": "Item", "properties": ["id", "label"], "domain": "ops", "classification": "restricted", "sensitivity": "internal"}],
                    "property_defs": [
                        {"name": "id", "type": "Int"},
                        {"name": "label", "type": "Text"}
                    ],
                    "mappings": [
                        {"source": "crm", "physical_type": "crm:items", "class": "Item",
                         "identity": ["id"], "property_map": {}, "authority": "system_of_record"}
                    ]
                }}),
            )
            .expect("ontology");
            let r2 = import(&k, &["items"]).unwrap();
            assert_eq!(
                r2["imported"]["items"], 2,
                "classification update lands: {r2}"
            );
            let rows2 = k.scan_by_type(&reader, "crm:items").unwrap();
            assert_eq!(rows2.len(), 2);
            assert_eq!(
                rows2[0].security.classification.as_deref(),
                Some("restricted")
            );
        });
    }

    #[test]
    fn an_import_under_an_ontology_it_cannot_read_is_refused_and_writes_nothing() {
        let (k, db) = (kernel(), crm_db("imp-unreadable"));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            // the active ontology (its keys and links decide which row is which) cannot be read
            let raw = k
                .clone_handle()
                .with_ungoverned_ontology_writes(true)
                .with_unvalidated_ontology_writes(true);
            crate::tools::tool_remember(
                &raw,
                &json!({
                    "subject": "admin", "roles": ["admin"], "type_name": "Ontology",
                    "properties": {"version": "1.0", "classes": ["CANARY-91c2"]},
                }),
            )
            .expect("stored as it is");
            drop(raw);
            let before = head(&k);
            let e = import(&k, &["customers"]).unwrap_err();
            assert!(e.contains("cannot be read"), "{e}");
            assert!(!e.contains("CANARY"), "{e}");
            assert!(live(&k, "crm:customers", None).is_empty(), "{e}");
            assert_eq!(head(&k), before, "a refused import wrote");
        });
    }

    #[test]
    fn an_import_whose_activated_ontology_version_is_lost_is_refused_and_writes_nothing() {
        let (k, db) = (kernel(), crm_db("imp-lost"));
        run(sqlite_source("crm", Some("acme")), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm", "tenant": "acme"}), "x").unwrap();
            let raw = k
                .clone_handle()
                .with_ungoverned_ontology_writes(true)
                .with_unvalidated_ontology_writes(true);
            let stored = crate::tools::tool_remember(
                &raw,
                &json!({
                    "subject": "admin", "roles": ["admin"], "type_name": "Ontology", "tenant": "acme",
                    "properties": {"namespace": "l", "version": "1", "classes": [{"name": "A"}]},
                }),
            )
            .expect("stored");
            let koid = stored["koid"].as_str().unwrap().to_string();
            // the record activates a version the store no longer holds: its keys cannot be known
            crate::tools::tool_remember(
                &raw,
                &json!({
                    "subject": "admin", "roles": ["admin"], "type_name": "aikoql:active-ontology",
                    "tenant": "acme",
                    "properties": {"ontology": koid, "namespace": "l", "version": 7,
                                   "semantic_version": "1.0.0", "transition": "publish",
                                   "decision": koid},
                }),
            )
            .expect("stored");
            drop(raw);
            let before = head(&k);
            let e = tool_sources_import(
                &k,
                &json!({"source": "crm", "tenant": "acme", "containers": ["customers"]}),
                "x",
            )
            .unwrap_err();
            assert!(e.contains("cannot be read"), "{e}");
            assert!(live(&k, "crm:customers", Some("acme")).is_empty(), "{e}");
            assert_eq!(head(&k), before, "a refused import wrote");
        });
    }

    #[test]
    fn a_tenant_sources_objects_land_in_that_tenant_only() {
        let (k, db) = (kernel(), crm_db("imp2"));
        run(sqlite_source("crm", Some("acme")), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm", "tenant": "acme"}), "x").unwrap();
            tool_sources_import(
                &k,
                &json!({"source": "crm", "tenant": "acme", "containers": ["customers"]}),
                "x",
            )
            .unwrap();
            assert_eq!(live(&k, "crm:customers", Some("acme")).len(), 1);
            assert!(live(&k, "crm:customers", None).is_empty());
            assert!(live(&k, "crm:customers", Some("globex")).is_empty());
        });
    }

    #[test]
    fn unknown_undiscovered_and_malformed_containers_are_client_errors() {
        let (k, db) = (kernel(), crm_db("imp3"));
        run(sqlite_source("crm", None), &db, || {
            let e = import(&k, &["customers"]).unwrap_err();
            assert!(e.contains(NO_SCHEMA), "not discovered yet: {e}");
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let e = import(&k, &["nope"]).unwrap_err();
            assert!(e.starts_with(INVALID), "{e}");
            for bad in [
                json!({"source": "crm"}),
                json!({"source": "crm", "containers": []}),
                json!({"source": "crm", "containers": "customers"}),
                json!({"source": "crm", "containers": [1]}),
                json!({"source": "crm", "containers": (0..101).map(|i| format!("t{i}")).collect::<Vec<_>>()}),
            ] {
                let e = tool_sources_import(&k, &bad, "x").unwrap_err();
                assert_eq!(crate::sources::status_for(&e), Some(400), "{bad} -> {e}");
            }
            assert!(
                live(&k, "crm:customers", None).is_empty(),
                "nothing was written"
            );
        });
    }

    #[test]
    fn the_row_cap_is_reported_never_silent() {
        let (k, db) = (kernel(), items_db("imp4", 5));
        let mut s = sqlite_source("crm", None);
        s.import_max_rows = 2;
        run(s, &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k, &["items"]).unwrap();
            assert_eq!(r["imported"]["items"], 2);
            assert_eq!(r["truncated"], json!(["items"]));
            assert_eq!(live(&k, "crm:items", None).len(), 2);
        });
    }

    #[test]
    fn import_records_per_container_freshness() {
        use aikoql_kernel::knowledge::governance::{source_freshness_koid, SOURCE_FRESHNESS_TYPE};
        let (k, db) = (kernel(), items_db("imp-fresh", 3));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k, &["items"]).unwrap();
            let run_id = r["run_id"].as_str().unwrap().to_string();
            let subject = crate::Subject::with_roles("test", &["admin"]).internal();
            let koid = source_freshness_koid(None, "crm", "crm:items");
            let ko = k.get(&subject, &koid).unwrap();
            assert_eq!(ko.metadata.type_name, SOURCE_FRESHNESS_TYPE);
            assert_eq!(
                ko.properties.get("source"),
                Some(&Value::Text("crm".into()))
            );
            assert_eq!(
                ko.properties.get("physical_type"),
                Some(&Value::Text("crm:items".into()))
            );
            assert_eq!(
                ko.properties.get("run_id"),
                Some(&Value::Text(run_id.clone()))
            );
            assert_eq!(ko.properties.get("truncated"), Some(&Value::Bool(false)));
            assert_eq!(ko.properties.get("imported"), Some(&Value::Int(3)));
            assert!(ko.properties.contains_key("as_of_ms"), "{ko:?}");
            // one import records one freshness entry per container, not one per
            // imported+unchanged key (a container is in both maps).
            assert_eq!(r["freshness_recorded"], json!(["crm:items"]), "{r}");

            // a changed row rewrites the same record (idempotent identity) and grows its history
            make(&db, "UPDATE items SET label = 'renamed' WHERE id = 1;");
            let r2 = import(&k, &["items"]).unwrap();
            let run_id2 = r2["run_id"].as_str().unwrap().to_string();
            assert_ne!(run_id2, run_id);
            let ko2 = k.get(&subject, &koid).unwrap();
            assert_eq!(ko2.properties.get("run_id"), Some(&Value::Text(run_id2)));
            assert_eq!(ko2.properties.get("imported"), Some(&Value::Int(1)));
            assert!(ko2.version > ko.version, "freshness history grows");
        });
    }

    #[test]
    fn red_team_freshness_refuses_forgery_and_mismatch() {
        use aikoql_kernel::knowledge::governance::{source_freshness_koid, SOURCE_FRESHNESS_TYPE};
        let k = kernel();
        let admin = crate::Subject::with_roles("admin", &["admin"]).internal();
        let user = crate::Subject::with_roles("user", &["viewer"]).internal();
        let mut props = BTreeMap::new();
        props.insert("source".to_string(), Value::Text("crm".into()));
        props.insert("physical_type".to_string(), Value::Text("crm:items".into()));
        props.insert("run_id".to_string(), Value::Text("r".into()));
        // a non-admin write is refused
        assert!(k
            .write_source_freshness(&user, "crm", "crm:items", props.clone())
            .is_err());
        // a record that misnames its source is refused, never silently rewritten
        let mut bad = props.clone();
        bad.insert("source".to_string(), Value::Text("other".into()));
        assert!(k
            .write_source_freshness(&admin, "crm", "crm:items", bad)
            .is_err());
        // the honest record is accepted and readable at its deterministic id
        k.write_source_freshness(&admin, "crm", "crm:items", props)
            .unwrap();
        let ko = k
            .get(&admin, &source_freshness_koid(None, "crm", "crm:items"))
            .unwrap();
        assert_eq!(ko.metadata.type_name, SOURCE_FRESHNESS_TYPE);
        assert_eq!(ko.properties.get("run_id"), Some(&Value::Text("r".into())));
    }

    #[test]
    fn importing_twice_changes_nothing_and_a_changed_row_updates_in_place() {
        let (k, db) = (kernel(), items_db("imp5", 4));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            import(&k, &["items"]).unwrap();
            let before = head(&k);
            let again = import(&k, &["items"]).unwrap();
            assert_eq!(again["imported"]["items"], 0);
            assert_eq!(again["unchanged"]["items"], 4);
            assert_eq!(
                head(&k),
                before,
                "an identical re-import must not move the journal"
            );
            assert_eq!(live(&k, "crm:items", None).len(), 4);
            make(&db, "UPDATE items SET label = 'renamed' WHERE id = 2;");
            let r = import(&k, &["items"]).unwrap();
            assert_eq!(
                (
                    r["imported"]["items"].clone(),
                    r["unchanged"]["items"].clone()
                ),
                (json!(1), json!(3))
            );
            let ko = live(&k, "crm:items", None)
                .into_iter()
                .find(|ko| ko.properties.get("id") == Some(&Value::Int(2)))
                .unwrap();
            assert_eq!(
                ko.properties.get("label"),
                Some(&Value::Text("renamed".into()))
            );
            assert_eq!(ko.version, 2);
        });
    }

    /// Key values that print alike are different rows: the number 1, the text '1' and the bytes
    /// '1' are three customers, not one row overwritten twice.
    #[test]
    fn keys_that_print_alike_are_different_rows() {
        let (k, db) = (kernel(), tmp_db("typedkeys"));
        make(
            &db,
            "CREATE TABLE things (k PRIMARY KEY, v TEXT);
             INSERT INTO things VALUES (1, 'int'), ('1', 'text'), (x'31', 'bytes');",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k, &["things"]).unwrap();
            assert_eq!(r["imported"]["things"], 3, "{r}");
            let mut vs: Vec<_> = live(&k, "crm:things", None)
                .iter()
                .map(|ko| format!("{:?}", ko.properties.get("v")))
                .collect();
            vs.sort();
            assert_eq!(vs.len(), 3, "{vs:?}");
            let again = import(&k, &["things"]).unwrap();
            assert_eq!(again["imported"]["things"], 0, "{again}");
        });
    }

    /// The parts of a composite key never run into each other: a separator byte, a slash, an
    /// empty string or a non-ASCII letter inside a part keeps every row its own object.
    #[test]
    fn composite_keys_with_separators_unicode_and_empty_parts_stay_distinct() {
        let (k, db) = (kernel(), tmp_db("compositekeys"));
        make(
            &db,
            "CREATE TABLE pairs (a TEXT, b TEXT, v INTEGER, PRIMARY KEY (a, b));
             INSERT INTO pairs VALUES ('x' || char(30) || 'y', 'z', 1), ('x', 'y' || char(30) || 'z', 2),
               ('a/', 'b', 3), ('a', '/b', 4), ('', 'é', 5), ('é', '', 6), ('', '', 7), ('e', 'é', 8);",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k, &["pairs"]).unwrap();
            assert_eq!(r["imported"]["pairs"], 8, "{r}");
            assert_eq!(live(&k, "crm:pairs", None).len(), 8);
        });
    }

    /// A row deleted from a table with a primary key is retired by the next import, and when it
    /// comes back it is a new generation: what the old one said stays under its old id.
    #[test]
    fn a_deleted_row_is_retired_and_returns_as_a_new_generation() {
        let (k, db) = (kernel(), items_db("retire", 3));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            import(&k, &["items"]).unwrap();
            let id_of = |k: &Kernel| {
                live(k, "crm:items", None)
                    .into_iter()
                    .find(|ko| ko.properties.get("id") == Some(&Value::Int(2)))
                    .map(|ko| ko.koid)
            };
            let first = id_of(&k).unwrap();
            make(&db, "DELETE FROM items WHERE id = 2;");
            let r = import(&k, &["items"]).unwrap();
            assert_eq!(r["pruned"]["items"], 1, "{r}");
            assert_eq!(live(&k, "crm:items", None).len(), 2);
            make(&db, "INSERT INTO items VALUES (2, 'back');");
            import(&k, &["items"]).unwrap();
            assert_eq!(live(&k, "crm:items", None).len(), 3);
            let back = id_of(&k).unwrap();
            assert_ne!(back, first, "a returning row is a new generation");
            let again = import(&k, &["items"]).unwrap();
            assert_eq!(
                (
                    again["imported"]["items"].clone(),
                    again["pruned"]["items"].clone()
                ),
                (json!(0), json!(0)),
                "{again}"
            );
        });
    }

    /// Two configured sources with a table of one name: each imports into its own type, named
    /// `<source>:<container>`, with its own object ids; neither overwrites, hides or is refused
    /// for the other, and importing again changes nothing.
    #[test]
    fn two_sources_with_one_table_name_import_into_their_own_types() {
        let k = kernel();
        let (a, b) = (crm_db("imp6a"), crm_db("imp6b"));
        with_test_sources(
            vec![sqlite_source("crm", None), sqlite_source("crm-prod", None)],
            vec![("crm".into(), conn(&a)), ("crm-prod".into(), conn(&b))],
            || {
                let into = |n: &str| {
                    tool_sources_discover(&k, &json!({"source": n}), "x").unwrap();
                    tool_sources_import(&k, &json!({"source": n, "containers": ["customers"]}), "x")
                        .unwrap()
                };
                for n in ["crm", "crm-prod"] {
                    let r = into(n);
                    assert_eq!(r["imported"]["customers"], 1, "{n}: {r}");
                    assert_eq!(r["skipped"], json!([]), "{n}: {r}");
                }
                let (crm, other) = (
                    live(&k, "crm:customers", None),
                    live(&k, "crm-prod:customers", None),
                );
                assert_eq!((crm.len(), other.len()), (1, 1));
                assert_ne!(crm[0].koid, other[0].koid);
                assert!(crm[0].metadata.tags.iter().any(|t| t == "src:crm"));
                assert!(other[0].metadata.tags.iter().any(|t| t == "src:crm-prod"));
                assert!(live(&k, "customers", None).is_empty());
                let again = into("crm");
                assert_eq!(
                    (
                        &again["imported"]["customers"],
                        &again["unchanged"]["customers"]
                    ),
                    (&json!(0), &json!(1)),
                    "{again}"
                );
                assert_eq!(live(&k, "crm:customers", None)[0].koid, crm[0].koid);
                // a query names each source's type, the hyphenated one too
                let empty = crate::OntologyRegistry::empty();
                for ty in ["crm:customers", "crm-prod:customers"] {
                    let q = format!("MATCH {ty} RETURN *");
                    let admin = crate::Subject::with_roles("admin", &["admin"]);
                    let body = crate::http::aikoql_endpoint(
                        &k,
                        &q,
                        &admin,
                        None,
                        &empty,
                        crate::semantic_query::Mode::Semantic,
                    )
                    .unwrap_or_else(|e| panic!("{q}: {e}"));
                    let r: J = serde_json::from_str(&body).unwrap();
                    assert_eq!(r["results"].as_array().map(Vec::len), Some(1), "{q}: {r}");
                }
            },
        );
    }

    /// A view that never answers in time: the source's own timeout ends the statement on the
    /// server, so the import comes back at its deadline (1s of a 30s sleep), writes nothing and
    /// leaves no statement running.
    #[test]
    fn live_postgres_an_import_past_the_timeout_is_cancelled_by_the_server() {
        let Ok(admin) = std::env::var("AIKOQL_TEST_PG_DSN") else {
            return;
        };
        let mut c = postgres::Client::connect(&admin, postgres::NoTls).unwrap();
        c.batch_execute("DROP DATABASE IF EXISTS src_slow_pg WITH (FORCE)")
            .unwrap();
        c.batch_execute("CREATE DATABASE src_slow_pg").unwrap();
        let dsn = admin.replace("dbname=knowledge", "dbname=src_slow_pg");
        postgres::Client::connect(&dsn, postgres::NoTls)
            .unwrap()
            .batch_execute(
                "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1);
                 CREATE VIEW slow AS SELECT id, pg_sleep(30)::text AS x FROM t;",
            )
            .unwrap();
        let k = kernel();
        let mut s = sqlite_source("pg", None);
        s.kind = crate::sources::SourceKind::Postgres;
        s.timeout_secs = 1;
        with_test_sources(vec![s], vec![("pg".into(), dsn.clone())], || {
            tool_sources_discover(&k, &json!({"source": "pg"}), "x").unwrap();
            let started = std::time::Instant::now();
            let out =
                tool_sources_import(&k, &json!({"source": "pg", "containers": ["slow"]}), "x");
            let took = started.elapsed();
            // a structural bound, not a timing pin: far inside the 30s the view would take
            assert!(
                took < std::time::Duration::from_secs(15),
                "{took:?}: {out:?}"
            );
            let text = format!("{out:?}");
            assert!(
                out.as_ref().is_err() || out.as_ref().unwrap()["imported"]["slow"] != 1,
                "{text}"
            );
            assert!(!text.contains("aikoql-dev-only"), "{text}");
            assert!(live(&k, "pg:slow", None).is_empty(), "{text}");
        });
        let busy: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = 'src_slow_pg' AND state = 'active'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(busy, 0, "the server stopped the statement");
        c.batch_execute("DROP DATABASE IF EXISTS src_slow_pg WITH (FORCE)")
            .unwrap();
    }

    /// A label, relationship type and property name that each try to leave their identifier:
    /// the import reads them as names, writes the nodes and the edge, and runs nothing else.
    #[test]
    fn live_neo4j_hostile_labels_types_and_properties_import_as_names() {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let (Some(uri), Some(user), Some(pass)) = (
            env("AIKOQL_TEST_NEO4J_URI"),
            env("AIKOQL_TEST_NEO4J_USER"),
            env("AIKOQL_TEST_NEO4J_PASSWORD"),
        ) else {
            return;
        };
        let auth = format!(
            "Basic {}",
            aikoql_neo4j::base64_encode(&format!("{user}:{pass}"))
        );
        let cypher = |stmts: Vec<J>| -> J {
            ureq::post(&format!("{}/db/neo4j/tx/commit", uri.trim_end_matches('/')))
                .set("Authorization", &auth)
                .send_json(json!({ "statements": stmts }))
                .unwrap()
                .into_json()
                .unwrap()
        };
        let (label, rel, prop) = (
            "Ho`stile) DETACH DELETE (z //",
            "R`]-() DETACH DELETE (z //",
            "we`ird} DETACH DELETE (z //",
        );
        let q = |s: &str| s.replace('`', "``");
        let clean = || {
            cypher(vec![
                json!({"statement": format!("MATCH (n:`{}`) DETACH DELETE n", q(label))}),
                json!({"statement": "MATCH (n:ZzImportCanary) DETACH DELETE n"}),
            ])
        };
        clean();
        let made = cypher(vec![
            json!({"statement": "CREATE (:ZzImportCanary {id: 1})"}),
            json!({"statement": format!(
                "CREATE (a:`{l}` {{id: 1, `{p}`: 'x'}})-[:`{r}` {{w: 2}}]->(b:`{l}` {{id: 2}})",
                l = q(label), p = q(prop), r = q(rel))}),
        ]);
        assert_eq!(made["errors"], json!([]), "{made}");
        let k = kernel();
        let mut s = sqlite_source("g", None);
        s.kind = crate::sources::SourceKind::Neo4j;
        let conn = uri.replacen("://", &format!("://{user}:{pass}@"), 1);
        with_test_sources(vec![s], vec![("g".into(), conn)], || {
            tool_sources_discover(&k, &json!({"source": "g"}), "x").unwrap();
            let r = tool_sources_import(&k, &json!({"source": "g", "containers": [label]}), "x")
                .unwrap();
            assert_eq!(r["imported"][label], 2, "{r}");
            let kos = live(&k, &format!("g:{label}"), None);
            assert_eq!(kos.len(), 2);
            assert!(
                kos.iter()
                    .any(|ko| ko.properties.get(prop) == Some(&Value::Text("x".into()))),
                "the hostile property is a name: {kos:?}"
            );
            assert!(
                kos.iter()
                    .any(|ko| ko.properties.contains_key(&format!("rel:{rel}"))),
                "the hostile type is a name: {kos:?}"
            );
        });
        let left = cypher(vec![
            json!({"statement": "MATCH (n:ZzImportCanary) RETURN count(n)"}),
        ]);
        assert_eq!(
            left["results"][0]["data"][0]["row"][0], 1,
            "nothing else ran: {left}"
        );
        clean();
    }

    /// An edge (and its properties map) whose target moved follows it; one to a node the import
    /// does not write (its label was skipped) goes, so nothing points at a missing object.
    #[test]
    fn an_edge_follows_a_moved_target_and_one_to_an_unwritten_node_goes() {
        let id = |n: u8| KOID::from_bytes([n; 16]);
        let mut ko = KnowledgeObject::new(
            id(1),
            aikoql_kernel::Metadata {
                type_name: "g:A".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            aikoql_kernel::SecurityDescriptor {
                owner: "test".into(),
                acl: vec![],
                classification: None,
            },
        );
        for to in [id(2), id(3)] {
            ko.relationships.push(RelationshipRef {
                rel_type: "R".into(),
                target: to,
                direction: Direction::Outbound,
            });
        }
        let edge = |to: &str| {
            let mut m = BTreeMap::new();
            m.insert("target".to_string(), Value::Text(to.into()));
            Value::Map(m)
        };
        ko.properties.insert(
            "rel:R".into(),
            Value::List(vec![
                edge(&id(2).to_hex()),
                edge(&id(3).to_hex()),
                edge("not-an-id"),
            ]),
        );
        ko.properties
            .insert("note".into(), Value::Text(id(2).to_hex()));
        let moved = HashMap::from([(id(2), id(9))]);
        let mut objects = vec![ko];
        retarget(&mut objects, &moved);
        let ko = &objects[0];
        let to: Vec<KOID> = ko.relationships.iter().map(|r| r.target).collect();
        assert_eq!(to, vec![id(9)]);
        assert_eq!(
            ko.properties["rel:R"],
            Value::List(vec![edge(&id(9).to_hex())])
        );
        assert_eq!(
            ko.properties["note"],
            Value::Text(id(2).to_hex()),
            "only rel:* maps move"
        );
    }

    /// Edges between two labels land on the node the graph says, whatever moved the nodes' ids:
    /// the tenant the source imports into, a declared identity key, or a node returning after
    /// it was retired.
    #[test]
    fn live_neo4j_edges_across_labels_point_at_the_imported_node() {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let (Some(uri), Some(user), Some(pass)) = (
            env("AIKOQL_TEST_NEO4J_URI"),
            env("AIKOQL_TEST_NEO4J_USER"),
            env("AIKOQL_TEST_NEO4J_PASSWORD"),
        ) else {
            return;
        };
        let auth = format!(
            "Basic {}",
            aikoql_neo4j::base64_encode(&format!("{user}:{pass}"))
        );
        let cypher = |stmt: &str| -> J {
            let r: J = ureq::post(&format!("{}/db/neo4j/tx/commit", uri.trim_end_matches('/')))
                .set("Authorization", &auth)
                .send_json(json!({ "statements": [{"statement": stmt}] }))
                .unwrap()
                .into_json()
                .unwrap();
            assert_eq!(r["errors"], json!([]), "{r}");
            r
        };
        let clean = || cypher("MATCH (n) WHERE n:ZzEdgePerson OR n:ZzEdgeCar DETACH DELETE n");
        clean();
        cypher(
            "CREATE (:ZzEdgePerson {id: 1})-[:ZZ_OWNS]->(:ZzEdgeCar {id: 10}), \
             (:ZzEdgePerson {id: 2})-[:ZZ_OWNS]->(:ZzEdgeCar {id: 20})",
        );
        let conn = uri.replacen("://", &format!("://{user}:{pass}@"), 1);
        // every person's one edge (and its properties map) names the live car the graph says;
        // `owner` of car 20 may have no edge (the car is gone)
        let check = |k: &Kernel, tenant: Option<&str>, car20: bool| {
            let cars: HashMap<KOID, Value> = live(k, "g:ZzEdgeCar", tenant)
                .into_iter()
                .map(|c| (c.koid, c.properties["id"].clone()))
                .collect();
            let people = live(k, "g:ZzEdgePerson", tenant);
            assert_eq!(
                (people.len(), cars.len()),
                (2, 1 + car20 as usize),
                "{tenant:?}"
            );
            for p in &people {
                let want = match p.properties["id"] {
                    Value::Int(1) => Value::Int(10),
                    _ if !car20 => {
                        assert!(p.relationships.is_empty(), "no car, no edge: {p:?}");
                        continue;
                    }
                    _ => Value::Int(20),
                };
                let owns: Vec<_> = p
                    .relationships
                    .iter()
                    .filter(|r| r.rel_type == "ZZ_OWNS")
                    .collect();
                assert_eq!(owns.len(), 1, "{tenant:?} {p:?}");
                assert_eq!(
                    cars.get(&owns[0].target),
                    Some(&want),
                    "{tenant:?}: the edge"
                );
                let Some(Value::List(l)) = p.properties.get("rel:ZZ_OWNS") else {
                    panic!("{p:?}")
                };
                let Value::Map(m) = &l[0] else {
                    panic!("{l:?}")
                };
                let Some(Value::Text(t)) = m.get("target") else {
                    panic!("{m:?}")
                };
                assert_eq!(
                    t,
                    &owns[0].target.to_hex(),
                    "{tenant:?}: the edge's properties"
                );
            }
        };
        let import = |k: &Kernel, tenant: Option<&str>| {
            let r = tool_sources_import(
                k,
                &json!({"source": "g", "tenant": tenant, "containers": ["ZzEdgePerson", "ZzEdgeCar"]}),
                "x",
            )
            .unwrap();
            assert_eq!(r["skipped"], json!([]), "{r}");
            r
        };
        for tenant in [None, Some("t1")] {
            let k = kernel();
            let mut s = sqlite_source("g", tenant);
            s.kind = crate::sources::SourceKind::Neo4j;
            with_test_sources(vec![s], vec![("g".into(), conn.clone())], || {
                tool_sources_discover(&k, &json!({"source": "g", "tenant": tenant}), "x").unwrap();
                import(&k, tenant);
                check(&k, tenant, true);
            });
        }
        // a declared key re-ids every node; a car that leaves is retired, and one that comes
        // back is a new generation its owner's edge follows
        let k = kernel();
        let mut s = sqlite_source("g", None);
        s.kind = crate::sources::SourceKind::Neo4j;
        with_test_sources(vec![s], vec![("g".into(), conn.clone())], || {
            tool_sources_discover(&k, &json!({"source": "g"}), "x").unwrap();
            let p = crate::sources::ontology::tool_sources_ontology(
                &k,
                &json!({"sources": ["g"], "preview": true}),
                "x",
            )
            .unwrap();
            let r = crate::sources::ontology::tool_sources_ontology(
                &k,
                &json!({"sources": ["g"], "preview": false, "fingerprints": p["fingerprints"],
                        "identities": {"g.ZzEdgePerson": ["id"], "g.ZzEdgeCar": ["id"]}}),
                "x",
            )
            .unwrap();
            assert_eq!(r["saved"], true, "{r}");
            import(&k, None);
            check(&k, None, true);
            let first: Vec<KOID> = live(&k, "g:ZzEdgeCar", None)
                .iter()
                .map(|c| c.koid)
                .collect();
            cypher("MATCH (c:ZzEdgeCar {id: 20}) DETACH DELETE c");
            let r = import(&k, None);
            assert_eq!(r["pruned"]["ZzEdgeCar"], 1, "{r}");
            check(&k, None, false);
            cypher("MATCH (p:ZzEdgePerson {id: 2}) CREATE (p)-[:ZZ_OWNS]->(:ZzEdgeCar {id: 20})");
            import(&k, None);
            check(&k, None, true);
            let back = live(&k, "g:ZzEdgeCar", None);
            assert!(
                back.iter().any(|c| !first.contains(&c.koid)),
                "the returning car is a new generation: {back:?}"
            );
        });
        clean();
    }

    /// A source that refuses the connection, and one that works: neither the replies nor the
    /// audit lines carry the connection string or its password.
    #[test]
    fn no_reply_or_audit_line_carries_the_connection_secret() {
        let dir = std::env::temp_dir().join(format!("aikoql-scrub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("store").to_string_lossy().to_string();
        let (secret, user) = ("zzSecretPw-41", "zzuser");
        // nothing listens on port 1: the driver's error names the target it tried
        let dead = format!(
            "host=127.0.0.1 port=1 user={user} password={secret} dbname=nope connect_timeout=2"
        );
        let mut pg = sqlite_source("pg", None);
        pg.kind = crate::sources::SourceKind::Postgres;
        let k = kernel();
        let crm = crm_db("scrub");
        with_test_sources(
            vec![pg, sqlite_source("crm", None)],
            vec![("pg".into(), dead.clone()), ("crm".into(), conn(&crm))],
            || {
                let mut replies = vec![];
                for args in [
                    json!({"source": "pg"}),
                    json!({"source": "pg", "mode": "profile"}),
                ] {
                    replies.push(format!("{:?}", tool_sources_discover(&k, &args, &db_path)));
                }
                replies.push(format!(
                    "{:?}",
                    tool_sources_import(
                        &k,
                        &json!({"source": "pg", "containers": ["t"]}),
                        &db_path
                    )
                ));
                replies.push(format!(
                    "{:?}",
                    tool_sources_discover(&k, &json!({"source": "crm"}), &db_path)
                ));
                replies.push(format!(
                    "{:?}",
                    tool_sources_import(
                        &k,
                        &json!({"source": "crm", "containers": ["customers"]}),
                        &db_path
                    )
                ));
                let audit = std::fs::read_to_string(crate::audit::audit_log_path(&db_path))
                    .unwrap_or_default();
                assert!(audit.lines().count() >= 4, "every call is audited: {audit}");
                for text in replies.iter().chain([&audit]) {
                    assert!(!text.contains(secret), "secret leaked: {text}");
                    assert!(!text.contains(&dead), "conn string leaked: {text}");
                    assert!(
                        !text.contains(&crm.to_string_lossy().to_string()),
                        "path leaked: {text}"
                    );
                }
            },
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- declared identity keys (docs/ONTOLOGY-IN-PRACTICE.md, Phase A) ----

    fn publish_with_identity(k: &Kernel, key: &str, cols: &[&str]) {
        let p = crate::sources::ontology::tool_sources_ontology(
            k,
            &json!({"sources": ["crm"], "preview": true}),
            "x",
        )
        .unwrap();
        let r = crate::sources::ontology::tool_sources_ontology(
            k,
            &json!({"sources": ["crm"], "preview": false, "fingerprints": p["fingerprints"],
                    "identities": {key: cols}}),
            "x",
        )
        .unwrap();
        assert_eq!(r["saved"], true, "{r}");
    }

    fn visits_of(k: &Kernel, who: &str) -> Option<(i64, u64)> {
        live(k, "crm:activity", None)
            .into_iter()
            .find(|ko| ko.properties.get("visitor") == Some(&Value::Text(who.into())))
            .and_then(|ko| match ko.properties.get("visits") {
                Some(Value::Int(n)) => Some((*n, ko.version)),
                _ => None,
            })
    }

    #[test]
    fn a_declared_identity_key_makes_a_re_import_update_in_place_and_prunes_what_vanished() {
        let (k, db) = (kernel(), tmp_db("idkey"));
        // no primary key, no unique constraint: the source says nothing about identity
        make(
            &db,
            "CREATE TABLE activity (visitor TEXT, visits INTEGER);
             INSERT INTO activity VALUES ('a', 1), ('b', 2);",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish_with_identity(&k, "crm.activity", &["visitor"]);
            let r = import(&k, &["activity"]).unwrap();
            assert_eq!(r["imported"]["activity"], 2, "{r}");
            assert_eq!(
                live(&k, "crm:activity", None).len(),
                2,
                "two rows, two objects"
            );

            // the source changes one row: the SAME object gets a second version
            make(&db, "UPDATE activity SET visits = 5 WHERE visitor = 'a';");
            let r = import(&k, &["activity"]).unwrap();
            assert_eq!(
                (
                    r["imported"]["activity"].clone(),
                    r["unchanged"]["activity"].clone()
                ),
                (json!(1), json!(1)),
                "{r}"
            );
            assert_eq!(
                live(&k, "crm:activity", None).len(),
                2,
                "no duplicate object"
            );
            assert_eq!(
                visits_of(&k, "a"),
                Some((5, 2)),
                "version 2 of the same object"
            );

            // a row that vanished from a complete import is retired, not left as a stale twin
            make(&db, "DELETE FROM activity WHERE visitor = 'b';");
            let r = import(&k, &["activity"]).unwrap();
            assert_eq!(r["pruned"]["activity"], 1, "{r}");
            assert!(visits_of(&k, "b").is_none(), "b is no longer live");
            assert_eq!(visits_of(&k, "a"), Some((5, 2)));

            // an ambiguous key is refused loudly: collapsing two rows would silently lose one
            make(&db, "INSERT INTO activity VALUES ('a', 9);");
            let before = head(&k);
            let r = import(&k, &["activity"]).unwrap();
            let why = r["skipped"][0]["reason"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            assert!(why.contains("not unique") && why.contains("visitor"), "{r}");
            assert_eq!(
                head(&k),
                before,
                "nothing was written for the refused container"
            );
            // ...and so is a row with no value for the key
            make(
                &db,
                "DELETE FROM activity WHERE visits = 9; INSERT INTO activity VALUES (NULL, 3);",
            );
            let r = import(&k, &["activity"]).unwrap();
            let why = r["skipped"][0]["reason"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            assert!(why.contains("no value") && why.contains("visitor"), "{r}");
        });
    }

    #[test]
    fn declaring_a_key_after_the_first_publish_retires_the_twins_an_earlier_import_left() {
        let (k, db) = (kernel(), tmp_db("latekey"));
        make(&db, "CREATE TABLE activity (visitor TEXT, visits INTEGER); INSERT INTO activity VALUES ('a', 1), ('b', 2);");
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            // first publish and import: no key declared, content decides identity
            let p = crate::sources::ontology::tool_sources_ontology(
                &k,
                &json!({"sources": ["crm"], "preview": true}),
                "x",
            )
            .unwrap();
            crate::sources::ontology::tool_sources_ontology(
                &k,
                &json!({"sources": ["crm"], "preview": false, "fingerprints": p["fingerprints"]}),
                "x",
            )
            .unwrap();
            import(&k, &["activity"]).unwrap();
            make(&db, "UPDATE activity SET visits = 5 WHERE visitor = 'a';");
            import(&k, &["activity"]).unwrap();
            assert_eq!(
                live(&k, "crm:activity", None).len(),
                3,
                "the old way: a change makes a twin"
            );
            // the owner now declares the key and publishes again over the existing ontology
            let p = crate::sources::ontology::tool_sources_ontology(
                &k,
                &json!({"sources": ["crm"], "preview": true, "identities": {"crm.activity": ["visitor"]}}),
                "x",
            )
            .unwrap();
            let r = crate::sources::ontology::tool_sources_ontology(
                &k,
                &json!({"sources": ["crm"], "preview": false, "fingerprints": p["fingerprints"],
                        "identities": {"crm.activity": ["visitor"]}, "expected_version": p["active_version"]}),
                "x",
            )
            .unwrap();
            assert_eq!(r["saved"], true, "a later key is a change: {r}");
            let r = import(&k, &["activity"]).unwrap();
            assert_eq!(
                r["pruned"]["activity"], 3,
                "every content-keyed object is retired and replaced: {r}"
            );
            assert_eq!(
                live(&k, "crm:activity", None).len(),
                2,
                "one object per visitor"
            );
            assert_eq!(visits_of(&k, "a").map(|v| v.0), Some(5));
        });
    }

    // ---- links: relationships declared by column values (Phase B) ----

    fn publish_with_link(k: &Kernel) {
        publish_with_link_in(k, None);
    }

    fn publish_with_link_in(k: &Kernel, tenant: Option<&str>) {
        let mut args = json!({"sources": ["crm"], "preview": true, "relationships":
            [{"name": "placed_by", "from": "crm.orders.customer_ref", "to": "crm.customers.id"}]});
        if let Some(t) = tenant {
            args["tenant"] = json!(t);
        }
        let p = crate::sources::ontology::tool_sources_ontology(k, &args, "x").unwrap();
        let mut apply = args.clone();
        apply["preview"] = json!(false);
        apply["fingerprints"] = p["fingerprints"].clone();
        let r = crate::sources::ontology::tool_sources_ontology(k, &apply, "x").unwrap();
        assert_eq!(r["saved"], true, "{r}");
        assert!(
            r["warnings"].to_string().find("link ignored").is_none(),
            "{r}"
        );
    }

    fn edges_of(k: &Kernel, order_id: i64) -> Vec<(String, aikoql_kernel::KOID)> {
        live(k, "crm:orders", None)
            .into_iter()
            .find(|ko| ko.properties.get("id") == Some(&Value::Int(order_id)))
            .map(|ko| {
                ko.relationships
                    .iter()
                    .map(|r| (r.rel_type.clone(), r.target))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_declared_link_becomes_a_relationship_to_the_row_it_names() {
        let (k, db) = (kernel(), tmp_db("link"));
        // no foreign key anywhere: the reference is only a column of text
        make(
            &db,
            "CREATE TABLE customers (id TEXT PRIMARY KEY, name TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_ref TEXT);
             INSERT INTO customers VALUES ('c1', 'Ann'), ('c2', 'Bob');
             INSERT INTO orders VALUES (1, 'c1'), (2, 'c2'), (3, 'nobody'), (4, NULL);",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish_with_link(&k);
            // targets first: the edges exist at once
            import(&k, &["customers"]).unwrap();
            let r = import(&k, &["orders"]).unwrap();
            let stats = &r["links"]["orders"]["placed_by"];
            assert_eq!(
                (
                    stats["linked"].clone(),
                    stats["dangling"].clone(),
                    stats["no_value"].clone()
                ),
                (json!(2), json!(1), json!(1)),
                "{r}"
            );
            let ann = live(&k, "crm:customers", None)
                .into_iter()
                .find(|c| c.properties.get("id") == Some(&Value::Text("c1".into())))
                .unwrap();
            assert_eq!(
                edges_of(&k, 1),
                vec![("placed_by".to_string(), ann.koid)],
                "order 1 points at Ann"
            );
            assert!(
                edges_of(&k, 3).is_empty(),
                "a reference to a row that does not exist is not an edge"
            );
            assert!(
                edges_of(&k, 4).is_empty(),
                "a NULL reference is not an edge"
            );

            // the missing customer arrives later: importing it links the dangling order at once
            make(&db, "INSERT INTO customers VALUES ('nobody', 'Late');");
            let r = import(&k, &["customers"]).unwrap();
            assert_eq!(
                r["relinked"]["crm:orders"]["placed_by"]["relinked"], 1,
                "only the order that gained an edge changed: {r}"
            );
            let r = import(&k, &["orders"]).unwrap();
            assert_eq!(r["imported"]["orders"], 0, "{r}");
            assert_eq!(edges_of(&k, 3).len(), 1);
            assert_eq!(edges_of(&k, 1).len(), 1, "the others keep theirs");
        });
    }

    /// A reference matches a key of its own kind: a number matches the number (1 and 1.0 are
    /// one value), the text "1" never matches the number 1, and that miss is named as such.
    #[test]
    fn a_reference_matches_only_a_key_of_its_own_kind() {
        let (k, db) = (kernel(), tmp_db("linktyped"));
        make(
            &db,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_ref);
             INSERT INTO customers VALUES (1, 'Ann'), (2, 'Bob');
             INSERT INTO orders VALUES (1, 1), (2, '1'), (3, 1.0), (4, 2.5);",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish_with_link(&k);
            import(&k, &["customers"]).unwrap();
            let r = import(&k, &["orders"]).unwrap();
            let stats = &r["links"]["orders"]["placed_by"];
            assert_eq!(
                (
                    stats["linked"].clone(),
                    stats["type_mismatch"].clone(),
                    stats["dangling"].clone()
                ),
                (json!(2), json!(1), json!(1)),
                "{r}"
            );
            assert!(edges_of(&k, 2).is_empty(), "the text '1' is not customer 1");
            assert_eq!(edges_of(&k, 3).len(), 1, "1.0 is customer 1");
        });
    }

    const SHOP: &str = "CREATE TABLE customers (id TEXT PRIMARY KEY, name TEXT);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_ref TEXT);
         INSERT INTO customers VALUES ('c1', 'Ann'), ('c2', 'Bob');
         INSERT INTO orders VALUES (1, 'c1'), (2, 'c2'), (3, 'nobody'), (4, NULL);";

    /// Every order's `placed_by` edges, by order id, with the target's key.
    fn graph(k: &Kernel, tenant: Option<&str>) -> BTreeMap<i64, Vec<String>> {
        let key_of: std::collections::HashMap<KOID, String> = live(k, "crm:customers", tenant)
            .into_iter()
            .map(|c| (c.koid, format!("{:?}", c.properties.get("id"))))
            .collect();
        live(k, "crm:orders", tenant)
            .into_iter()
            .map(|o| {
                let Some(Value::Int(id)) = o.properties.get("id") else {
                    panic!("order id")
                };
                let to = o
                    .relationships
                    .iter()
                    .filter(|r| r.rel_type == "placed_by")
                    .map(|r| {
                        key_of
                            .get(&r.target)
                            .cloned()
                            .unwrap_or_else(|| format!("gone {}", r.target))
                    })
                    .collect();
                (*id, to)
            })
            .collect()
    }

    /// Importing the orders before or after their customers, or both in one call, ends in one
    /// graph: when the customers arrive, the orders that named them are linked; a second run
    /// writes nothing, and the orders' own source still owns them.
    #[test]
    fn the_import_order_does_not_change_the_graph() {
        let mut graphs = Vec::new();
        for (n, order) in [
            &[&["customers"][..], &["orders"]][..],
            &[&["orders"], &["customers"]],
            &[&["orders", "customers"]],
        ]
        .iter()
        .enumerate()
        {
            let (k, db) = (kernel(), tmp_db(&format!("linkorder{n}")));
            make(&db, SHOP);
            run(sqlite_source("crm", None), &db, || {
                tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
                publish_with_link(&k);
                for names in order.iter() {
                    let r = import(&k, names).unwrap();
                    assert_eq!(r["skipped"], json!([]), "{r}");
                }
                graphs.push(graph(&k, None));
                let again = import(&k, &["orders", "customers"]).unwrap();
                assert_eq!(
                    (
                        again["imported"]["orders"].clone(),
                        again["imported"]["customers"].clone(),
                        again["skipped"].clone()
                    ),
                    (json!(0), json!(0), json!([])),
                    "a second run writes nothing: {again}"
                );
            });
        }
        assert_eq!(graphs[0][&1], ["Some(Text(\"c1\"))"], "{:?}", graphs[0]);
        assert_eq!(graphs[1], graphs[0], "orders first");
        assert_eq!(graphs[2], graphs[0], "both in one call");
    }

    /// A target row that is retired drops the edges to it at once (the orders are not
    /// re-imported); when it comes back the edges go to its new generation.
    #[test]
    fn a_retired_target_drops_its_edges_and_a_returning_one_gets_them_back() {
        let (k, db) = (kernel(), tmp_db("linkretire"));
        make(&db, SHOP);
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish_with_link(&k);
            import(&k, &["customers"]).unwrap();
            import(&k, &["orders"]).unwrap();
            make(&db, "DELETE FROM customers WHERE id = 'c1';");
            let r = import(&k, &["customers"]).unwrap();
            assert_eq!(r["pruned"]["customers"], 1, "{r}");
            assert!(
                graph(&k, None)[&1].is_empty(),
                "no edge to a retired row: {:?}",
                graph(&k, None)
            );
            make(&db, "INSERT INTO customers VALUES ('c1', 'Ann again');");
            import(&k, &["customers"]).unwrap();
            assert_eq!(
                graph(&k, None)[&1],
                ["Some(Text(\"c1\"))"],
                "{:?}",
                graph(&k, None)
            );
        });
    }

    /// One source configured in two tenants: customers arriving in one tenant never link the
    /// other tenant's orders, even with the same keys.
    #[test]
    fn customers_arriving_in_one_tenant_never_link_another_tenants_orders() {
        // publishes tenant ontologies, which refresh the process-wide tenant registries
        let _serial = crate::http::ontology_serial();
        let (k, db) = (kernel(), tmp_db("linktenant"));
        make(&db, SHOP);
        with_test_sources(
            vec![
                sqlite_source("crm", Some("t1")),
                sqlite_source("crm", Some("t2")),
            ],
            vec![("crm".into(), conn(&db))],
            || {
                for t in ["t1", "t2"] {
                    tool_sources_discover(&k, &json!({"source": "crm", "tenant": t}), "x").unwrap();
                    publish_with_link_in(&k, Some(t));
                }
                tool_sources_import(
                    &k,
                    &json!({"source": "crm", "tenant": "t1", "containers": ["orders"]}),
                    "x",
                )
                .unwrap();
                tool_sources_import(
                    &k,
                    &json!({"source": "crm", "tenant": "t2", "containers": ["customers"]}),
                    "x",
                )
                .unwrap();
                assert!(
                    graph(&k, Some("t1")).values().all(Vec::is_empty),
                    "{:?}",
                    graph(&k, Some("t1"))
                );
                tool_sources_import(
                    &k,
                    &json!({"source": "crm", "tenant": "t1", "containers": ["customers"]}),
                    "x",
                )
                .unwrap();
                assert_eq!(graph(&k, Some("t1"))[&1], ["Some(Text(\"c1\"))"]);
                let t2_customers: HashSet<KOID> = live(&k, "crm:customers", Some("t2"))
                    .iter()
                    .map(|c| c.koid)
                    .collect();
                assert!(
                    live(&k, "crm:orders", Some("t1"))
                        .iter()
                        .flat_map(|o| &o.relationships)
                        .all(|r| !t2_customers.contains(&r.target)),
                    "an edge crossed tenants"
                );
            },
        );
    }

    /// Seeded: imports in any order, customers deleted and coming back, references changed. After
    /// importing both containers the graph is exactly what the source says (an order links the one
    /// customer whose id equals its reference), and importing again writes nothing.
    #[test]
    fn links_follow_the_source_whatever_the_order_fuzz() {
        let mut seed = 0x0bad_5eedu64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..4 {
            let (k, db) = (kernel(), tmp_db(&format!("linkfuzz{round}")));
            make(&db, SHOP);
            run(sqlite_source("crm", None), &db, || {
                tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
                publish_with_link(&k);
                for _ in 0..25 {
                    let c = format!("c{}", next(4));
                    match next(6) {
                        0 => make(&db, &format!("DELETE FROM customers WHERE id = '{c}';")),
                        1 => make(
                            &db,
                            &format!("INSERT OR IGNORE INTO customers VALUES ('{c}', 'x');"),
                        ),
                        2 => make(
                            &db,
                            &format!(
                                "UPDATE orders SET customer_ref = '{c}' WHERE id = {};",
                                next(4) + 1
                            ),
                        ),
                        3 => drop(import(&k, &["orders"]).unwrap()),
                        4 => drop(import(&k, &["customers"]).unwrap()),
                        _ => drop(import(&k, &["customers", "orders"]).unwrap()),
                    }
                }
                import(&k, &["orders"]).unwrap();
                import(&k, &["customers"]).unwrap();
                // what the source says, straight from the file
                let conn = rusqlite::Connection::open(&db).unwrap();
                let customers: HashSet<String> = conn
                    .prepare("SELECT id FROM customers")
                    .unwrap()
                    .query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                let want: BTreeMap<i64, Vec<String>> = conn
                    .prepare("SELECT id, customer_ref FROM orders")
                    .unwrap()
                    .query_map([], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .map(|(id, to)| {
                        let to = to.filter(|t| customers.contains(t));
                        (
                            id,
                            to.map(|t| format!("{:?}", Some(Value::Text(t))))
                                .into_iter()
                                .collect(),
                        )
                    })
                    .collect();
                assert_eq!(graph(&k, None), want, "round {round}");
                let again = import(&k, &["customers", "orders"]).unwrap();
                assert_eq!(
                    (
                        again["imported"]["orders"].clone(),
                        again["imported"]["customers"].clone()
                    ),
                    (json!(0), json!(0)),
                    "round {round}: {again}"
                );
            });
        }
    }

    /// One relationship name on two domains: orders are `owner`-linked to customers and invoices
    /// to accounts, with the same key value on both targets. TRAVERSE from each reaches only its
    /// own target: a relationship is identified by its name and its domain.
    #[test]
    fn one_link_name_on_two_domains_traverses_to_each_ones_own_target() {
        let (k, db) = (kernel(), tmp_db("twodomains"));
        make(
            &db,
            "CREATE TABLE customers (id TEXT PRIMARY KEY, name TEXT);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, plan TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, ref TEXT);
             CREATE TABLE invoices (id INTEGER PRIMARY KEY, ref TEXT);
             INSERT INTO customers VALUES ('k1', 'Ann');
             INSERT INTO accounts VALUES ('k1', 'gold');
             INSERT INTO orders VALUES (1, 'k1');
             INSERT INTO invoices VALUES (1, 'k1');",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let mut args = json!({"sources": ["crm"], "preview": true, "relationships": [
                {"name": "owner", "from": "crm.orders.ref", "to": "crm.customers.id"},
                {"name": "owner", "from": "crm.invoices.ref", "to": "crm.accounts.id"}]});
            let p = crate::sources::ontology::tool_sources_ontology(&k, &args, "x").unwrap();
            args["preview"] = json!(false);
            args["fingerprints"] = p["fingerprints"].clone();
            let r = crate::sources::ontology::tool_sources_ontology(&k, &args, "x").unwrap();
            assert_eq!(r["saved"], true, "{r}");
            import(&k, &["customers", "accounts", "orders", "invoices"]).unwrap();
            let admin = crate::Subject::with_roles("test", &["admin"]);
            let reached = |q: &str| -> Vec<String> {
                let c = crate::semantic_query::compile(
                    q,
                    &admin,
                    None,
                    &crate::OntologyRegistry::empty(),
                )
                .unwrap();
                let a = crate::semantic_query::run(
                    &k,
                    &c,
                    crate::semantic_query::Mode::Semantic,
                    crate::semantic_query::Shape {
                        extensions: false,
                        per_row_provenance: false,
                    },
                    None,
                )
                .unwrap();
                let rows = a.to_json();
                rows["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|r| r["koid"].as_str().map(String::from))
                    .collect()
            };
            let one = |ty: &str| live(&k, ty, None)[0].koid.to_hex();
            assert_eq!(
                reached("MATCH crm:orders TRAVERSE owner RETURN *"),
                [one("crm:customers")]
            );
            assert_eq!(
                reached("MATCH crm:invoices TRAVERSE owner RETURN *"),
                [one("crm:accounts")]
            );
        });
    }

    #[test]
    fn an_ambiguous_target_is_never_guessed() {
        let (k, db) = (kernel(), tmp_db("linkamb"));
        // two customers share the code a row refers to: no honest edge exists
        make(
            &db,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, code TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_ref TEXT);
             INSERT INTO customers VALUES (1, 'X'), (2, 'X'), (3, 'Y');
             INSERT INTO orders VALUES (1, 'X'), (2, 'Y');",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let args = json!({"sources": ["crm"], "preview": true, "relationships":
                [{"name": "placed_by", "from": "crm.orders.customer_ref", "to": "crm.customers.code"}]});
            let p = crate::sources::ontology::tool_sources_ontology(&k, &args, "x").unwrap();
            let mut apply = args.clone();
            apply["preview"] = json!(false);
            apply["fingerprints"] = p["fingerprints"].clone();
            crate::sources::ontology::tool_sources_ontology(&k, &apply, "x").unwrap();
            import(&k, &["customers"]).unwrap();
            let r = import(&k, &["orders"]).unwrap();
            let stats = &r["links"]["orders"]["placed_by"];
            assert_eq!(
                (stats["linked"].clone(), stats["ambiguous"].clone()),
                (json!(1), json!(1)),
                "{r}"
            );
            assert!(
                edges_of(&k, 1).is_empty(),
                "code X names two customers: no edge"
            );
            assert_eq!(edges_of(&k, 2).len(), 1);
        });
    }

    #[test]
    fn a_row_deleted_at_the_source_and_later_inserted_again_is_visible_again() {
        let (k, db) = (kernel(), tmp_db("revive"));
        make(
            &db,
            "CREATE TABLE activity (visitor TEXT, visits INTEGER);
             INSERT INTO activity VALUES ('a', 1), ('b', 2);",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish_with_identity(&k, "crm.activity", &["visitor"]);
            import(&k, &["activity"]).unwrap();
            make(&db, "DELETE FROM activity WHERE visitor = 'b';");
            let r = import(&k, &["activity"]).unwrap();
            assert_eq!(r["pruned"]["activity"], 1, "{r}");
            assert_eq!(live(&k, "crm:activity", None).len(), 1);
            // 'b' returns: its id was tombstoned, and the kernel never revives a tombstone
            make(&db, "INSERT INTO activity VALUES ('b', 9);");
            import(&k, &["activity"]).unwrap();
            assert_eq!(
                visits_of(&k, "b").map(|v| v.0),
                Some(9),
                "the returning row must be visible"
            );
            assert_eq!(live(&k, "crm:activity", None).len(), 2);
            // and a quiet re-import changes nothing
            let r = import(&k, &["activity"]).unwrap();
            assert_eq!(r["imported"]["activity"], 0, "{r}");
            assert_eq!(live(&k, "crm:activity", None).len(), 2);
        });
    }

    #[test]
    fn import_never_writes_to_the_source_file() {
        let (k, db) = (kernel(), items_db("imp7", 3));
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let before = std::fs::read(&db).unwrap();
            import(&k, &["items"]).unwrap();
            assert_eq!(std::fs::read(&db).unwrap(), before);
        });
    }

    #[test]
    fn hostile_container_names_import_as_exact_types() {
        let (k, db) = (kernel(), tmp_db("imp8"));
        make(&db, "CREATE TABLE \"we\"\"ird name\" (id INTEGER PRIMARY KEY, \"it's\" TEXT); INSERT INTO \"we\"\"ird name\" VALUES (1, 'x'); CREATE TABLE \"order\" (id INTEGER PRIMARY KEY); INSERT INTO \"order\" VALUES (9);");
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let r = import(&k, &["we\"ird name", "order"]).unwrap();
            assert_eq!(r["imported"]["we\"ird name"], 1);
            assert_eq!(r["imported"]["order"], 1);
            assert_eq!(
                live(&k, "crm:we\"ird name", None)[0].properties.get("it's"),
                Some(&Value::Text("x".into()))
            );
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
    }

    #[test]
    fn fuzzed_rows_import_exactly_and_reimport_is_a_no_op() {
        let iters = std::env::var("AIKOQL_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(2_000)
            / 100;
        for seed in 1..=iters.max(8) {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let (k, db) = (kernel(), tmp_db(&format!("imp-f{seed}")));
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE f (id INTEGER PRIMARY KEY, t TEXT, n INTEGER, x REAL, b BLOB)",
            )
            .unwrap();
            let rows = 1 + r.next() % 40;
            for id in 0..rows as i64 {
                let text: Option<String> = match r.next() % 6 {
                    0 => None,
                    1 => Some(String::new()),
                    2 => Some("a\u{0}b\n\"'`;--".into()),
                    3 => Some("💥\u{202e}ünï".into()),
                    4 => Some("L".repeat(100_000)),
                    _ => Some(format!("row {id}")),
                };
                let n: Option<i64> = [None, Some(i64::MIN), Some(i64::MAX), Some(0), Some(-1)]
                    [(r.next() % 5) as usize];
                let x: Option<f64> =
                    [None, Some(f64::INFINITY), Some(-0.0), Some(1.5e300)][(r.next() % 4) as usize];
                let b: Option<Vec<u8>> = r.next().is_multiple_of(3).then(|| vec![0u8, 255, 7]);
                c.execute(
                    "INSERT INTO f VALUES (?1,?2,?3,?4,?5)",
                    rusqlite::params![id, text, n, x, b],
                )
                .unwrap();
            }
            drop(c);
            run(sqlite_source("crm", None), &db, || {
                tool_sources_discover(&k, &json!({"source": "crm"}), "x")
                    .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
                let r1 = import(&k, &["f"]).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
                assert_eq!(r1["imported"]["f"], rows, "seed {seed}");
                assert_eq!(live(&k, "crm:f", None).len() as u64, rows, "seed {seed}");
                let before = head(&k);
                let r2 = import(&k, &["f"]).unwrap();
                assert_eq!(
                    (r2["imported"]["f"].clone(), r2["unchanged"]["f"].clone()),
                    (json!(0), json!(rows)),
                    "seed {seed}"
                );
                assert_eq!(head(&k), before, "seed {seed}: re-import must be a no-op");
            });
        }
    }

    #[test]
    fn the_audit_line_names_ids_only() {
        let (k, db) = (kernel(), crm_db("imp9"));
        let log = std::env::temp_dir().join(format!("aikoql-import-audit-{}", std::process::id()));
        let log = log.to_str().unwrap().to_string();
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            tool_sources_import(
                &k,
                &json!({"source": "crm", "containers": ["customers"], "subject": "alice"}),
                &log,
            )
            .unwrap();
        });
        let path = crate::audit::audit_log_path(&log);
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(
            text.contains("imported") && text.contains("customers"),
            "{text}"
        );
        assert!(
            !text.contains("a@x.test") && !text.contains(db.to_str().unwrap()),
            "no row values or paths: {text}"
        );
    }

    // ---- property rules: the importer is the store's own service ----

    /// A deployed rule hiding `props` of `ty` from every principal; `None`
    /// is the malformed form (not a list) that hides every property of every type.
    fn hide_from_everyone(k: &Kernel, ty: Option<&str>, props: Option<&[&str]>) {
        let mut req = aikoql_kernel::RememberRequest::create(
            crate::Subject::with_roles("root", &["admin"]),
            aikoql_kernel::Metadata {
                type_name: "aikoql:policy".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        let t = |s: &str| Value::Text(s.into());
        for (key, v) in [
            ("name", t("hide")),
            ("effect", t("deny")),
            ("action", t("read")),
        ] {
            req.properties.insert(key.into(), v);
        }
        if let Some(ty) = ty {
            req.properties.insert("resource_type".into(), t(ty));
        }
        req.properties.insert(
            "properties".into(),
            match props {
                Some(p) => Value::List(p.iter().map(|s| t(s)).collect()),
                None => t("not a list"),
            },
        );
        k.remember(req).unwrap();
    }

    #[test]
    fn a_rerun_under_a_rule_hiding_the_link_columns_writes_nothing_and_keeps_the_edges() {
        let (k, db) = (kernel(), tmp_db("hidelink"));
        make(
            &db,
            "CREATE TABLE customers (id TEXT PRIMARY KEY, name TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_ref TEXT);
             INSERT INTO customers VALUES ('c1', 'Ann'), ('c2', 'Bob');
             INSERT INTO orders VALUES (1, 'c1'), (2, 'c2');",
        );
        run(sqlite_source("crm", None), &db, || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish_with_link(&k);
            import(&k, &["customers"]).unwrap();
            import(&k, &["orders"]).unwrap();
            assert_eq!(edges_of(&k, 1).len(), 1);
            hide_from_everyone(&k, Some("crm:customers"), Some(&["id"]));
            hide_from_everyone(&k, Some("crm:orders"), Some(&["customer_ref"]));
            let before = head(&k);
            let a = import(&k, &["customers"]).unwrap();
            let b = import(&k, &["orders"]).unwrap();
            assert_eq!(a["imported"]["customers"], 0, "{a}");
            assert_eq!(b["imported"]["orders"], 0, "{b}");
            assert_eq!(b["unchanged"]["orders"], 2, "{b}");
            assert_eq!(b["links"]["orders"]["placed_by"]["linked"], 2, "{b}");
            assert_eq!(head(&k), before, "an unchanged source writes nothing");
            assert_eq!(edges_of(&k, 1).len(), 1);
            assert_eq!(edges_of(&k, 2).len(), 1);

            // a changed hidden value at the source still lands
            make(&db, "UPDATE orders SET customer_ref = 'c1' WHERE id = 2;");
            let r = import(&k, &["orders"]).unwrap();
            assert_eq!(r["imported"]["orders"], 1, "{r}");
            assert_eq!(
                edges_of(&k, 2),
                edges_of(&k, 1),
                "order 2 now points at Ann"
            );
            let o2 = live(&k, "crm:orders", None)
                .into_iter()
                .find(|ko| ko.properties.get("id") == Some(&Value::Int(2)))
                .unwrap();
            assert_eq!(
                o2.properties.get("customer_ref"),
                Some(&Value::Text("c1".into()))
            );
        });
    }

    #[test]
    fn a_malformed_rule_hiding_everything_does_not_stop_the_sources_own_work() {
        let (k, db) = (kernel(), tmp_db("hideall"));
        make(
            &db,
            "CREATE TABLE customers (id TEXT PRIMARY KEY, name TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_ref TEXT);
             INSERT INTO customers VALUES ('c1', 'Ann');
             INSERT INTO orders VALUES (1, 'c1');",
        );
        run(sqlite_source("crm", None), &db, || {
            // publishing is the caller's own write: under this rule it would be refused
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            publish_with_link(&k);
            hide_from_everyone(&k, None, None);
            crate::http::refresh_ontologies(&k);
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            import(&k, &["customers"]).unwrap();
            let r = import(&k, &["orders"]).unwrap();
            assert_eq!(r["links"]["orders"]["placed_by"]["linked"], 1, "{r}");
            assert_eq!(edges_of(&k, 1).len(), 1);
            let again = import(&k, &["orders"]).unwrap();
            assert_eq!(again["imported"]["orders"], 0, "{again}");
        });
    }
}

/// A metric answered over really imported rows: the importer's type names, its stored column
/// names and the edges it draws for a declared link are what the planner and executor read.
#[cfg(test)]
pub(crate) mod metric_over_imported_rows {
    use super::*;
    use crate::json;
    use crate::sources::service::tool_sources_discover;
    use crate::sources::testkit::*;
    use crate::sources::with_test_sources;
    use aikoql_kernel::knowledge::metric::AggFunc;
    use aikoql_kernel::knowledge::metric_plan::{plan, Question};
    use aikoql_kernel::metric_exec::{run, Context};
    use aikoql_kernel::{
        Aggregation, Cardinality, DefinitionStatus, DimensionDef, MetricDef, MetricExpr, OnEmpty,
        OntologyDef, SemanticRef, TimeSemantics,
    };

    /// The owner's refinement of the generated ontology: the amount is a decimal named `total`
    /// (its stored column stays `amount`), the order time a timestamp, the link N:1, and a
    /// revenue metric sliced by the customer's region.
    fn refine(def: &mut OntologyDef) {
        let order = def.classes.get_mut("Order").expect("Order");
        order.properties.retain(|p| p != "amount");
        order.properties.push("total".into());
        let mut total = def.property_defs["amount"].clone();
        total.name = "total".into();
        // a decimal is a Float with a declared precision and scale
        total.value_type = "Float".into();
        total.decimal = Some((12, 2));
        def.property_defs.insert("total".into(), total);
        def.property_defs.get_mut("placed_at").unwrap().value_type = "DateTime".into();
        let orders = def
            .mappings
            .iter_mut()
            .find(|m| m.physical_type == "crm:orders")
            .unwrap();
        orders.property_map.insert("amount".into(), "total".into());
        for r in def.relationships.values_mut() {
            r.cardinality = Some(Cardinality::ManyToOne);
        }
        def.dimensions.push(DimensionDef {
            id: "region".into(),
            name: "Region".into(),
            aliases: vec![],
            description: None,
            property: SemanticRef::Property {
                class: "Customer".into(),
                property: "region".into(),
            },
            levels: vec![],
            unit: None,
            evidence_refs: vec![],
            status: DefinitionStatus::Published,
        });
        def.metrics.push(MetricDef {
            id: "revenue".into(),
            name: "Revenue".into(),
            aliases: vec![aikoql_kernel::TermAlias {
                text: "income".into(),
                locale: None,
                preferred: false,
                source: None,
            }],
            description: None,
            expression: MetricExpr::Agg {
                func: AggFunc::Sum,
                arg: Box::new(MetricExpr::Property {
                    class: "Order".into(),
                    property: "total".into(),
                }),
                filter: None,
            },
            grain: vec![SemanticRef::Class("Order".into())],
            dimensions: vec!["region".into()],
            filters: vec![],
            unit: None,
            aggregation: Some(Aggregation::Additive),
            time: Some(TimeSemantics {
                time: SemanticRef::Property {
                    class: "Order".into(),
                    property: "placed_at".into(),
                },
                timezone: "UTC".into(),
            }),
            on_empty: Some(OnEmpty::Zero),
            evidence_refs: vec![],
            certification: None,
            status: DefinitionStatus::Published,
        });
    }

    /// Runs `f` on a store holding the imported orders and customers and the owner's refined,
    /// published ontology: `revenue` (sum of Order.total, by `region`, timed on `placed_at`).
    pub(crate) fn with_revenue(f: impl FnOnce(&Kernel)) {
        with_revenue_on(kernel(), f)
    }

    /// [`with_revenue`] on a kernel the caller opened (over a storage engine of its own).
    pub(crate) fn with_revenue_on(k: std::sync::Arc<Kernel>, f: impl FnOnce(&Kernel)) {
        let _serial = crate::http::ontology_serial();
        let db = tmp_db("metric-import");
        make(
            &db,
            "CREATE TABLE customers (id TEXT PRIMARY KEY, region TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_ref TEXT, amount DECIMAL(12,2), placed_at TEXT);
             INSERT INTO customers VALUES ('c1', 'EU'), ('c2', 'IN');
             INSERT INTO orders VALUES
               (1, 'c1', 100.25, '2026-01-10T12:00:00Z'),
               (2, 'c2', 30.10, '2026-02-03T12:00:00Z'),
               (3, NULL, 20, '2026-02-05T12:00:00Z'),
               (4, 'nobody', 5.05, '2026-02-06T12:00:00Z');",
        );
        let src = sqlite_source("crm", None);
        with_test_sources(vec![src], vec![("crm".into(), conn(&db))], || {
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let args = json!({"sources": ["crm"], "preview": true, "relationships":
                [{"name": "placed_by", "from": "crm.orders.customer_ref", "to": "crm.customers.id"}]});
            let p = crate::sources::ontology::tool_sources_ontology(&k, &args, "x").unwrap();
            let mut apply = args.clone();
            apply["preview"] = json!(false);
            apply["fingerprints"] = p["fingerprints"].clone();
            crate::sources::ontology::tool_sources_ontology(&k, &apply, "x").unwrap();
            for c in ["customers", "orders"] {
                tool_sources_import(&k, &json!({"source": "crm", "containers": [c]}), "x").unwrap();
            }
            // the owner refines and saves it the way any edit is saved
            let (ko, _) = crate::http::active_ontology_for(&k, None).unwrap();
            let mut def = OntologyDef::from_ko(&ko).unwrap();
            refine(&mut def);
            let definition: serde_json::Map<String, J> = def
                .to_property_map()
                .iter()
                .map(|(key, v)| (key.clone(), crate::helpers::value_to_json(v)))
                .collect();
            crate::tools::tool_save_ontology(
                &k,
                &json!({"subject": "admin", "roles": ["admin"], "definition": definition,
                        "expected_version": ko.version}),
            )
            .expect("save the refined ontology");
            f(&k);
        });
    }

    #[test]
    fn revenue_by_region_over_imported_rows_and_import_drawn_edges() {
        with_revenue(|k| {
            let (ko, _) = crate::http::active_ontology_for(k, None).unwrap();
            let def = OntologyDef::from_ko(&ko).unwrap();

            let answer = |group_by: &[&str]| {
                let q = Question {
                    metric: "revenue".into(),
                    group_by: group_by.iter().map(|g| g.to_string()).collect(),
                    ..Default::default()
                };
                let p = plan(&def, &q).unwrap_or_else(|e| panic!("{e:?}"));
                let a = run(
                    k,
                    &crate::Subject::with_roles("admin", &["admin"]),
                    None,
                    &def,
                    &p,
                    &Context::default(),
                )
                .unwrap_or_else(|e| panic!("{e:?}"));
                a.groups
                    .iter()
                    .map(|g| {
                        let key: Vec<String> = g
                            .key
                            .iter()
                            .map(|(_, v)| match v {
                                aikoql_kernel::Value::Text(t) => t.clone(),
                                aikoql_kernel::Value::Null => "null".into(),
                                other => format!("{other:?}"),
                            })
                            .collect();
                        (key.join("/"), g.value.to_string())
                    })
                    .collect::<Vec<_>>()
            };
            let pairs = |xs: &[(&str, &str)]| {
                xs.iter()
                    .map(|(a, b)| (a.to_string(), b.to_string()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(answer(&[]), pairs(&[("", "155.40")]));
            // a missing reference and a dangling one both keep their fact under a null region
            assert_eq!(
                answer(&["region"]),
                pairs(&[("EU", "100.25"), ("IN", "30.10"), ("null", "25.05")])
            );
        });
    }

    #[test]
    fn red_team_dangling_policy_reject_blocks_initial_import_and_relink() {
        use aikoql_kernel::knowledge::ontology::{
            Cardinality, ClassDef, LinkDef, MappingEntry, OntologyDef, PropertyDef, RelDef,
        };
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let db = std::env::temp_dir().join("rt-dangling-reject.sqlite");
        let _ = std::fs::remove_file(&db);
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE parents (id INTEGER PRIMARY KEY);
                 INSERT INTO parents VALUES (1);
                 CREATE TABLE children (id INTEGER PRIMARY KEY, parent_id INTEGER);
                 INSERT INTO children VALUES (10, 999);",
            )
            .unwrap();
        }
        let s = sqlite_source("src", None);
        let mut def = OntologyDef {
            namespace: "rt_dangling".into(),
            version: "1".into(),
            ..Default::default()
        };
        for cls in ["Parent", "Child"] {
            def.classes.insert(
                cls.into(),
                ClassDef {
                    name: cls.into(),
                    properties: vec!["id".into()],
                    ..Default::default()
                },
            );
        }
        def.property_defs.insert(
            "id".into(),
            PropertyDef {
                name: "id".into(),
                value_type: "Int".into(),
                ..Default::default()
            },
        );
        def.insert_relationship(RelDef {
            name: "of_parent".into(),
            domain: Some("Child".into()),
            range: Some("Parent".into()),
            cardinality: Some(Cardinality::ManyToOne),
            max_count: Some(1),
            dangling_policy: Some("reject".into()),
            extra: Default::default(),
        });
        def.mappings.push(MappingEntry {
            source: "src".into(),
            physical_type: "src:parents".into(),
            class: "Parent".into(),
            identity: vec!["id".into()],
            ..Default::default()
        });
        def.mappings.push(MappingEntry {
            source: "src".into(),
            physical_type: "src:children".into(),
            class: "Child".into(),
            identity: vec!["id".into()],
            links: vec![LinkDef {
                name: "of_parent".into(),
                column: "parent_id".into(),
                target_source: "src".into(),
                target_type: "src:parents".into(),
                target_column: "id".into(),
                dangling_policy: None,
                extra: Default::default(),
            }],
            ..Default::default()
        });
        let admin = Subject::with_roles("admin", &["admin"]);
        k.publish_ontology(aikoql_kernel::knowledge::governance::Publication::direct(
            admin,
            None,
            0,
            aikoql_kernel::Metadata {
                type_name: "aikoql:ontology".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["manual".into()],
            },
            def.to_property_map(),
        ))
        .unwrap();

        with_test_sources(vec![s], vec![("src".into(), conn(&db))], || {
            tool_sources_discover(&k, &json!({"source": "src"}), "x").unwrap();
            // Import parents first.
            let p_out = tool_sources_import(
                &k,
                &json!({"source": "src", "containers": ["parents"]}),
                "x",
            )
            .unwrap();
            assert_eq!(p_out["imported"]["parents"], json!(1));
            // Child row references missing parent 999 -> rejected, 0 stored.
            let c_out = tool_sources_import(
                &k,
                &json!({"source": "src", "containers": ["children"]}),
                "x",
            )
            .unwrap();
            assert_eq!(c_out["rejected"]["children"], json!(1), "{c_out}");
            assert!(
                c_out["imported"].get("children").is_none(),
                "must not write rejected container: {c_out}"
            );
            // Fix child row so initial import succeeds, then delete parent and confirm relink() refuses.
            {
                let c = rusqlite::Connection::open(&db).unwrap();
                c.execute_batch("UPDATE children SET parent_id = 1 WHERE id = 10;")
                    .unwrap();
            }
            let c_ok = tool_sources_import(
                &k,
                &json!({"source": "src", "containers": ["children"]}),
                "x",
            )
            .unwrap();
            assert_eq!(c_ok["imported"]["children"], json!(1), "{c_ok}");
            {
                let c = rusqlite::Connection::open(&db).unwrap();
                c.execute_batch("DELETE FROM parents; INSERT INTO parents VALUES (2);")
                    .unwrap();
            }
            let p2 = tool_sources_import(
                &k,
                &json!({"source": "src", "containers": ["parents"]}),
                "x",
            )
            .unwrap();
            let relink_stat = &p2["relinked"]["src:children"]["of_parent"];
            assert_eq!(relink_stat["rejected_by_policy"], json!(true), "{p2}");
            assert_eq!(relink_stat["relinked"], json!(0), "{p2}");
        });
    }

    #[test]
    fn p16_import_and_query_emit_bounded_prometheus_metrics() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let db = std::env::temp_dir().join("p16-metrics-src.sqlite");
        let _ = std::fs::remove_file(&db);
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);
                 INSERT INTO items VALUES (1, 'a'), (2, 'b');",
            )
            .unwrap();
        }
        let s = sqlite_source("p16src", None);
        with_test_sources(vec![s], vec![("p16src".into(), conn(&db))], || {
            tool_sources_discover(&k, &json!({"source": "p16src"}), "x").unwrap();
            let out = tool_sources_import(
                &k,
                &json!({"source": "p16src", "containers": ["items"]}),
                "x",
            )
            .unwrap();
            assert_eq!(out["imported"]["items"], json!(2));
            assert!(out["duration_ms"].as_u64().is_some());
            assert_eq!(out["partial_failures"], json!([]));
        });
        let prom = crate::http::prometheus_metrics(&k, None);
        for metric in [
            "aikoql_source_import_rows_total{outcome=\"imported\"}",
            "aikoql_source_import_rows_total{outcome=\"unchanged\"}",
            "aikoql_source_import_rows_total{outcome=\"pruned\"}",
            "aikoql_source_import_rows_total{outcome=\"skipped\"}",
            "aikoql_source_import_links_total{status=\"linked\"}",
            "aikoql_source_import_links_total{status=\"dangling\"}",
            "aikoql_source_import_runs_total{outcome=\"ok\"}",
            "aikoql_source_import_seconds_total",
            "aikoql_ontology_active_version",
            "aikoql_semantic_queries_total{kind=\"scan\"}",
            "aikoql_semantic_queries_total{kind=\"join\"}",
            "aikoql_semantic_query_duration_seconds_total{kind=\"join\"}",
            "aikoql_semantic_query_rows_total{kind=\"join\"}",
        ] {
            assert!(prom.contains(metric), "missing {metric} in:\n{prom}");
        }
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn p16_backup_restore_preserves_ontology_identities_links_objects_and_canonical_state() {
        use aikoql_kernel::knowledge::ontology::{
            Cardinality, ClassDef, LinkDef, MappingEntry, OntologyDef, PropertyDef, RelDef,
        };
        let _serial = crate::http::ontology_serial();
        let base = std::env::temp_dir().join(format!("aikoql-p16-br-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let src_dir = base.join("live");
        let backup_dir = base.join("backup");
        let restored_dir = base.join("restored");
        let db_file = base.join("src.sqlite");
        {
            let c = rusqlite::Connection::open(&db_file).unwrap();
            c.execute_batch(
                "CREATE TABLE parents (id INTEGER PRIMARY KEY, label TEXT);
                 INSERT INTO parents VALUES (1, 'Alpha');
                 CREATE TABLE children (id INTEGER PRIMARY KEY, parent_id INTEGER, title TEXT);
                 INSERT INTO children VALUES (10, 1, 'ChildTen');",
            )
            .unwrap();
        }
        let (k, admin) = crate::engine::open_kernel_auto(src_dir.to_str().unwrap()).unwrap();
        let admin = admin.expect("v2 storage admin");
        let mut def = OntologyDef {
            namespace: "p16_br".into(),
            version: "1".into(),
            ..Default::default()
        };
        for cls in ["Parent", "Child"] {
            def.classes.insert(
                cls.into(),
                ClassDef {
                    name: cls.into(),
                    properties: vec!["id".into()],
                    ..Default::default()
                },
            );
        }
        def.property_defs.insert(
            "id".into(),
            PropertyDef {
                name: "id".into(),
                value_type: "Int".into(),
                ..Default::default()
            },
        );
        def.insert_relationship(RelDef {
            name: "of_parent".into(),
            domain: Some("Child".into()),
            range: Some("Parent".into()),
            cardinality: Some(Cardinality::ManyToOne),
            max_count: Some(1),
            dangling_policy: None,
            extra: Default::default(),
        });
        def.mappings.push(MappingEntry {
            source: "brsrc".into(),
            physical_type: "brsrc:parents".into(),
            class: "Parent".into(),
            identity: vec!["id".into()],
            ..Default::default()
        });
        def.mappings.push(MappingEntry {
            source: "brsrc".into(),
            physical_type: "brsrc:children".into(),
            class: "Child".into(),
            identity: vec!["id".into()],
            links: vec![LinkDef {
                name: "of_parent".into(),
                column: "parent_id".into(),
                target_source: "brsrc".into(),
                target_type: "brsrc:parents".into(),
                target_column: "id".into(),
                dangling_policy: None,
                extra: Default::default(),
            }],
            ..Default::default()
        });
        let admin_subj = Subject::with_roles("admin", &["admin"]);
        let pub_res = k
            .publish_ontology(aikoql_kernel::knowledge::governance::Publication::direct(
                admin_subj.clone(),
                None,
                0,
                aikoql_kernel::Metadata {
                    type_name: "aikoql:ontology".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec!["manual".into()],
                },
                def.to_property_map(),
            ))
            .unwrap();
        let s = sqlite_source("brsrc", None);
        with_test_sources(vec![s], vec![("brsrc".into(), conn(&db_file))], || {
            tool_sources_discover(&k, &json!({"source": "brsrc"}), "x").unwrap();
            tool_sources_import(
                &k,
                &json!({"source": "brsrc", "containers": ["parents", "children"]}),
                "x",
            )
            .unwrap();
        });
        // Create a canonical entity object representing resolved state.
        let mut canon = KnowledgeObject {
            koid: KOID([0x91; 16]),
            version: 0,
            commit_ts: 0,
            metadata: aikoql_kernel::Metadata {
                type_name: "aikoql:entity".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["canonical".into()],
            },
            properties: BTreeMap::from([
                ("class".into(), Value::Text("Parent".into())),
                ("identity_key".into(), Value::Text("1".into())),
            ]),
            semantic: None,
            relationships: vec![],
            event_refs: vec![],
            security: aikoql_kernel::SecurityDescriptor {
                owner: "admin".into(),
                acl: vec![],
                classification: None,
            },
            lifecycle: aikoql_kernel::Lifecycle {
                state: aikoql_kernel::LifecycleState::Active,
                origin: aikoql_kernel::Origin::Human,
            },
            extensions: aikoql_kernel::ExtensionMap::new(),
        };
        let mut req =
            aikoql_kernel::RememberRequest::create(admin_subj.clone(), canon.metadata.clone());
        req.koid = Some(canon.koid);
        req.properties = canon.properties.clone();
        k.remember(req).unwrap();
        canon.koid = KOID([0x91; 16]);

        let seq_before = k.journal_head().unwrap().0;
        let children_before = k.scan_by_type(&admin_subj, "brsrc:children").unwrap();
        assert_eq!(children_before.len(), 1);
        assert_eq!(children_before[0].relationships.len(), 1);
        let child_edge_target = children_before[0].relationships[0].target;

        std::fs::create_dir_all(&backup_dir).unwrap();
        admin.snapshot_to(&backup_dir).unwrap();
        drop(admin);
        drop(k);

        crate::admin::run_restore(backup_dir.to_str().unwrap(), restored_dir.to_str().unwrap());
        let (kr, _) = crate::engine::open_kernel_auto(restored_dir.to_str().unwrap()).unwrap();
        assert_eq!(kr.journal_head().unwrap().0, seq_before);
        let (ont_after, _) = crate::http::active_ontology_for(&kr, None).unwrap();
        assert_eq!(ont_after.koid, pub_res.koid);
        assert_eq!(ont_after.version, pub_res.version);
        let def_after = OntologyDef::from_ko(&ont_after).unwrap();
        assert_eq!(def_after.mappings[0].identity, vec!["id"]);
        let children_after = kr.scan_by_type(&admin_subj, "brsrc:children").unwrap();
        assert_eq!(children_after.len(), 1);
        assert_eq!(children_after[0].relationships.len(), 1);
        assert_eq!(children_after[0].relationships[0].target, child_edge_target);
        assert!(kr.get(admin_subj, &canon.koid).is_ok());

        let _ = std::fs::remove_dir_all(&base);
    }
}
