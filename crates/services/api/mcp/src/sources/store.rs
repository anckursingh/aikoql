//! The source's schema as knowledge: `aikoql:source` (one per source),
//! `aikoql:source-table` (one per container, fields and references as
//! properties), `aikoql:schema-run` (one per run that changed something) and
//! `aikoql:source-profile` (one per profiled container, kept apart from the schema
//! so a profile never moves the fingerprint and a schema run never erases one).
//! Versions give schema history through the normal MVCC; an unchanged
//! fingerprint writes nothing. No connection string is ever stored.

use super::introspect::Profiles;
use super::SourceConfig;
use crate::helpers::{parse_properties, value_to_json};
use crate::{
    json, ExtensionMap, Kernel, Metadata, Origin, ReferentialPolicy, RememberRequest,
    SecurityDescriptor, Subject, Value, J,
};
use aikoql_ingestion::{
    diff_metadata, ConnectorMetadata, ContainerInfo, ReferenceInfo, SchemaDiff,
};
use aikoql_kernel::{ForgetMode, KnowledgeObject, PropertyMap, SourceSchemaGrant};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Mutex;

pub(crate) const T_SOURCE: &str = "aikoql:source";
pub(crate) const T_TABLE: &str = "aikoql:source-table";
pub(crate) const T_RUN: &str = "aikoql:schema-run";
pub(crate) const T_PROFILE: &str = "aikoql:source-profile";
/// One per source: what its last profile run's link check found, for the schema it ran on.
pub(crate) const T_LINKS: &str = "aikoql:source-links";

/// One snapshot writer at a time: a check-then-write over KOs must not race
/// with itself (single-node; discovery is a rare admin action).
static WRITER: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug)]
pub(crate) struct SnapshotOutcome {
    pub run_koid: Option<String>,
    pub fingerprint: String,
    pub changed: bool,
    pub diff: SchemaDiff,
    pub previous_fingerprint: Option<String>,
}

fn subject(src: &SourceConfig) -> Subject {
    let s = Subject::with_roles("source-discovery", &["admin"]).internal();
    match &src.tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    }
}

fn text<'a>(ko: &'a KnowledgeObject, key: &str) -> Option<&'a str> {
    match ko.properties.get(key) {
        Some(Value::Text(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn props_of(j: &J) -> PropertyMap {
    parse_properties(&json!({ "properties": j })).unwrap_or_default()
}

fn json_of(ko: &KnowledgeObject, key: &str) -> J {
    ko.properties.get(key).map(value_to_json).unwrap_or(J::Null)
}

/// This source's live KOs of one type (same tenant, same source name).
fn owned(k: &Kernel, src: &SourceConfig, ty: &str) -> Result<Vec<KnowledgeObject>, String> {
    let key = if ty == T_SOURCE { "name" } else { "source" };
    let mut out = Vec::new();
    for ko in k
        .scan_by_type(&subject(src), ty)
        .map_err(|e| e.to_string())?
    {
        if ko.metadata.tenant.as_deref() == src.tenant.as_deref()
            && text(&ko, key) == Some(src.name.as_str())
            && ko.security.owner == "system"
            && ko.security.acl.is_empty()
            && ko.security.classification.is_none()
            && k.source_schema_trust_version(&ko.koid)
                .map_err(|e| e.to_string())?
                .is_some()
        {
            out.push(ko);
        }
    }
    Ok(out)
}

fn write(
    k: &Kernel,
    src: &SourceConfig,
    ty: &str,
    existing: Option<&KnowledgeObject>,
    props: PropertyMap,
    note: &str,
) -> Result<String, String> {
    let request = RememberRequest {
        context: subject(src).into(),
        koid: existing.map(|e| e.koid),
        expected_version: Some(existing.map_or(0, |e| e.version)),
        idempotency_key: None,
        metadata: Metadata {
            type_name: ty.into(),
            tenant: src.tenant.clone(),
            schema_version: 1,
            tags: vec![],
        },
        properties: props,
        semantic: None,
        relationships: vec![],
        security: Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        }),
        extensions: ExtensionMap::new(),
        origin: Origin::System,
        note: Some(note.into()),
        referential_policy: ReferentialPolicy::default(),
    };
    let r = k
        .remember_source_schema(request, &SourceSchemaGrant::for_connector())
        .map_err(|e| e.to_string())?;
    Ok(r.koid.to_hex())
}

fn sha_hex(body: &str) -> String {
    Sha256::digest(body.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Hash of a container's schema (row counts are volatile and excluded).
fn container_hash(c: &ContainerInfo) -> String {
    let mut stable = c.clone();
    stable.row_count = None;
    sha_hex(&serde_json::to_string(&stable).unwrap_or_default())
}

fn tombstone(
    k: &Kernel,
    src: &SourceConfig,
    ko: &KnowledgeObject,
    why: &str,
) -> Result<(), String> {
    let subject = subject(src);
    let note = Some(why.into());
    let result = k.forget_source_schema(
        subject,
        &ko.koid,
        ForgetMode::Tombstone,
        Some(ko.version),
        note,
        &SourceSchemaGrant::for_connector(),
    );
    result.map(|_| ()).map_err(|e| e.to_string())
}

fn by_name(kos: Vec<KnowledgeObject>) -> BTreeMap<String, KnowledgeObject> {
    kos.into_iter()
        .filter_map(|ko| text(&ko, "name").map(|n| (n.to_string(), ko.clone())))
        .collect()
}

/// What a profile measures; bumped when the profile code changes what it stores.
/// profile/3: a revealed low-cardinality column keeps its distinct code list (PR 12 R1).
const PROFILE_POLICY: &str = "profile/3";

/// What a container's profile was measured against: the container's recorded schema, the profile code
/// and the source settings that shape what a profile holds. A profile on any other basis is stale.
/// The connection string is left out: it holds the source's secret.
fn profile_basis(src: &SourceConfig, schema_hash: &str) -> String {
    sha_hex(
        &json!({
            "schema": schema_hash,
            "policy": PROFILE_POLICY,
            "kind": format!("{:?}", src.kind),
            "url_env": src.url_env,
            "database": src.database,
            "sample_limit": src.sample_limit,
            "profile_max_bytes": src.profile_max_bytes,
            "exclude": src.exclude,
            "reveal": src.reveal,
        })
        .to_string(),
    )
}

/// Each recorded container's schema hash, by name.
fn schema_hashes(k: &Kernel, src: &SourceConfig) -> Result<BTreeMap<String, String>, String> {
    Ok(owned(k, src, T_TABLE)?
        .iter()
        .filter_map(|ko| Some((text(ko, "name")?.to_string(), text(ko, "hash")?.to_string())))
        .collect())
}

/// Store each container's profile with its basis; an unchanged one writes nothing and one for a
/// container no longer profiled is tombstoned. Returns how many profiles were written.
pub(crate) fn record_profiles(
    k: &Kernel,
    src: &SourceConfig,
    profiles: &Profiles,
) -> Result<usize, String> {
    let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let mut existing = by_name(owned(k, src, T_PROFILE)?);
    let schema = schema_hashes(k, src)?;
    let mut written = 0;
    for (name, p) in &profiles.containers {
        let body = serde_json::to_value(p).map_err(|e| e.to_string())?;
        let hash = sha_hex(&body.to_string());
        let basis = profile_basis(src, schema.get(name).map_or("", String::as_str));
        let old = existing.remove(name);
        let same = |ko: &KnowledgeObject, key: &str, v: &str| text(ko, key) == Some(v);
        if old
            .as_ref()
            .is_some_and(|ko| same(ko, "hash", &hash) && same(ko, "basis", &basis))
        {
            continue;
        }
        write(
            k,
            src,
            T_PROFILE,
            old.as_ref(),
            props_of(&json!({
                "source": src.name,
                "name": name,
                "hash": hash,
                "basis": basis,
                "profile": body,
            })),
            "source profile recorded",
        )?;
        written += 1;
    }
    for gone in existing.values() {
        tombstone(k, src, gone, "container no longer profiled")?;
    }
    Ok(written)
}

/// The record of a link check, as stored. Its digest leaves out when it was observed, so the same
/// verdict on the same data is the same record.
const VERIFY_POLICY: &str = "verify_links/4";

fn links_body(r: &super::introspect::LinkRecord) -> (J, String) {
    let all = |ls: &[aikoql_ingestion::LinkSuggestion]| -> Vec<J> {
        ls.iter().map(aikoql_ingestion::link_json).collect()
    };
    let v = &r.verified;
    let body = json!({
        "policy": VERIFY_POLICY,
        "links": all(&v.links),
        "rejected": all(&v.rejected),
        "junctions": v.junctions,
        "candidates_cut": r.candidates_cut,
        "recovery_limited": r.recovery_limited,
        "kept_cut": r.kept_cut,
        "considered": r.considered,
        "probes": v.probes,
        "probes_cut": v.probes_cut,
    });
    let mut stable = body.clone();
    for key in ["links", "rejected"] {
        for l in stable[key].as_array_mut().into_iter().flatten() {
            if let Some(v) = l.get_mut("verification").and_then(J::as_object_mut) {
                v.remove("observed_at");
            }
        }
    }
    (body, sha_hex(&stable.to_string()))
}

/// Store the source's link check for the schema `fingerprint`; the same verdict on the same schema
/// writes nothing. Returns whether it wrote.
pub(crate) fn record_links(
    k: &Kernel,
    src: &SourceConfig,
    fingerprint: &str,
    r: &super::introspect::LinkRecord,
) -> Result<bool, String> {
    let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let old = owned(k, src, T_LINKS)?.into_iter().next();
    let (body, digest) = links_body(r);
    if old.as_ref().is_some_and(|ko| {
        text(ko, "digest") == Some(digest.as_str()) && text(ko, "fingerprint") == Some(fingerprint)
    }) {
        return Ok(false);
    }
    write(
        k,
        src,
        T_LINKS,
        old.as_ref(),
        props_of(
            &json!({"source": src.name, "name": "links", "fingerprint": fingerprint,
                         "digest": digest, "record": body}),
        ),
        "source links checked",
    )?;
    Ok(true)
}

/// A stored link check that still applies.
pub(crate) struct StoredLinks {
    pub links: Vec<aikoql_ingestion::LinkSuggestion>,
    pub rejected: Vec<aikoql_ingestion::LinkSuggestion>,
    pub junctions: Vec<String>,
    pub considered: Vec<(String, String)>,
    pub digest: String,
    pub policy: String,
}

/// The source's stored link check, if it was made on the schema `fingerprint`; one made on another
/// schema no longer applies.
pub(crate) fn latest_links(
    k: &Kernel,
    src: &SourceConfig,
    fingerprint: &str,
) -> Result<Option<StoredLinks>, String> {
    let Some(ko) = owned(k, src, T_LINKS)?
        .into_iter()
        .find(|ko| text(ko, "fingerprint") == Some(fingerprint))
    else {
        return Ok(None);
    };
    let record = json_of(&ko, "record");
    let unreadable = || {
        format!(
            "source {}: the stored link check is unreadable; profile the source again",
            src.name
        )
    };
    let read = |key: &str| -> Result<Vec<aikoql_ingestion::LinkSuggestion>, String> {
        record[key]
            .as_array()
            .ok_or_else(unreadable)?
            .iter()
            .map(|j| aikoql_ingestion::link_from_json(j).ok_or_else(unreadable))
            .collect()
    };
    Ok(Some(StoredLinks {
        links: read("links")?,
        rejected: read("rejected")?,
        junctions: serde_json::from_value(record["junctions"].clone()).map_err(|_| unreadable())?,
        considered: serde_json::from_value(record["considered"].clone())
            .map_err(|_| unreadable())?,
        digest: text(&ko, "digest").unwrap_or_default().to_string(),
        policy: match record.get("policy") {
            None => "verify_links/1",
            Some(p) => p.as_str().ok_or_else(unreadable)?,
        }
        .to_string(),
    }))
}

/// The links one set of sources offers, the same for preview and a recorded run: within a source
/// whose link check applies, the checked links replace the name rule's from each column to each
/// parent it considered; any other name-rule link, and every link across sources, stands.
pub(crate) struct ChosenLinks {
    /// Single-column links: whole in their `from` and `to`.
    pub links: Vec<aikoql_ingestion::LinkSuggestion>,
    /// Links over a composite key: whole only in their `join`, so never offered where `{name, from,
    /// to}` is all that is taken.
    pub composite: Vec<aikoql_ingestion::LinkSuggestion>,
    pub rejected: Vec<aikoql_ingestion::LinkSuggestion>,
    pub junctions: Vec<String>,
    /// (source, digest, verification policy) of each link check used.
    pub checks: Vec<(String, String, String)>,
}

pub(crate) fn choose_links(
    k: &Kernel,
    snapshots: &[(SourceConfig, ConnectorMetadata)],
    name_rule: Vec<aikoql_ingestion::LinkSuggestion>,
) -> Result<ChosenLinks, String> {
    let mut out = ChosenLinks {
        links: name_rule,
        composite: Vec::new(),
        rejected: Vec::new(),
        junctions: Vec::new(),
        checks: Vec::new(),
    };
    for (src, meta) in snapshots {
        let Some(mut stored) = latest_links(k, src, &meta.fingerprint())? else {
            continue;
        };
        // a check stored before AIKOQL-005 (or before a re-admission was withdrawn) on the same
        // schema may join through a loader column: nothing naming one is reused
        let (_, gone) = aikoql_ingestion::business_schema(
            &src.name,
            src.kind.as_str(),
            meta,
            &src.admit_reserved,
        );
        let reserved: std::collections::BTreeSet<String> = gone
            .iter()
            .map(|e| format!("{}.{}.{}", src.name, e.container, e.field))
            .collect();
        let names_reserved = |l: &aikoql_ingestion::LinkSuggestion| {
            let joins = l
                .detail
                .iter()
                .flat_map(|d| d.join_from.iter().chain(&d.join_to));
            [&l.from, &l.to]
                .into_iter()
                .chain(joins)
                .any(|c| reserved.contains(c))
        };
        // a junction is a table whose key its links cover: one that rested on a dropped link goes
        let mut lost_tables = std::collections::BTreeSet::new();
        for l in stored.links.iter().chain(&stored.rejected) {
            if names_reserved(l) {
                // by whole path: a source, table or column name may itself hold a dot
                let table = meta.containers.iter().find(|c| {
                    c.fields
                        .iter()
                        .any(|f| format!("{}.{}.{}", src.name, c.name, f.name) == l.from)
                });
                if let Some(c) = table {
                    lost_tables.insert(format!("{}.{}", src.name, c.name));
                }
            }
        }
        stored.links.retain(|l| !names_reserved(l));
        stored.rejected.retain(|l| !names_reserved(l));
        stored.considered.retain(|(f, _)| !reserved.contains(f));
        stored.junctions.retain(|j| !lost_tables.contains(j));
        // A profile may confirm a new relationship, or retain an existing name-rule link. An
        // unverified profile-only candidate has no additional evidence to justify a new proposal.
        let established: std::collections::BTreeSet<(&str, &str)> = out
            .links
            .iter()
            .map(|l| (l.from.as_str(), l.to.as_str()))
            .collect();
        stored.links.retain(|l| {
            l.detail
                .as_ref()
                .is_some_and(|d| d.status == aikoql_ingestion::LinkStatus::Verified)
                || (l.detail.as_ref().is_none_or(|d| d.join_from.len() == 1)
                    && established.contains(&(l.from.as_str(), l.to.as_str())))
        });
        // field path -> container path, by whole path: a source name may itself hold a dot
        let container_of: std::collections::BTreeMap<String, String> = meta
            .containers
            .iter()
            .flat_map(|c| {
                c.fields.iter().map(move |f| {
                    (
                        format!("{}.{}.{}", src.name, c.name, f.name),
                        format!("{}.{}", src.name, c.name),
                    )
                })
            })
            .collect();
        let considered: std::collections::BTreeSet<(&str, &str)> = stored
            .considered
            .iter()
            .map(|(f, p)| (f.as_str(), p.as_str()))
            .collect();
        out.links.retain(|l| {
            !container_of
                .get(&l.to)
                .is_some_and(|p| considered.contains(&(l.from.as_str(), p.as_str())))
        });
        let (composite, single): (Vec<_>, Vec<_>) = stored
            .links
            .into_iter()
            .partition(|l| l.detail.as_ref().is_some_and(|d| d.join_from.len() > 1));
        // links are matched by name within their table on publish: a checked link never takes a
        // name another link from its table already has
        let table_of = |from: &str| container_of.get(from).cloned().unwrap_or_default();
        let mut taken: std::collections::BTreeSet<(String, String)> = out
            .links
            .iter()
            .map(|l| (table_of(&l.from), l.name.clone()))
            .collect();
        for mut l in single {
            let table = table_of(&l.from);
            if taken.contains(&(table.clone(), l.name.clone())) {
                let col = l.from.get(table.len() + 1..).unwrap_or_default();
                let base = format!("{}_{col}", l.name);
                l.name = (1..)
                    .map(|n| {
                        if n == 1 {
                            base.clone()
                        } else {
                            format!("{base}_{n}")
                        }
                    })
                    .find(|name| !taken.contains(&(table.clone(), name.clone())))
                    .expect("a free name");
            }
            taken.insert((table, l.name.clone()));
            out.links.push(l);
        }
        out.composite.extend(composite);
        out.rejected.extend(stored.rejected);
        out.junctions.extend(stored.junctions);
        out.checks
            .push((src.name.clone(), stored.digest, stored.policy));
    }
    Ok(out)
}

/// The stored profiles of the source that are current, by container: measured against the schema
/// recorded now, by this profile code, under the source's settings now. A stale one is left out.
pub(crate) fn latest_profiles(
    k: &Kernel,
    src: &SourceConfig,
) -> Result<BTreeMap<String, super::introspect::Profiled>, String> {
    let schema = schema_hashes(k, src)?;
    owned(k, src, T_PROFILE)?
        .iter()
        .filter(|ko| {
            let name = text(ko, "name").unwrap_or_default();
            let basis = profile_basis(src, schema.get(name).map_or("", String::as_str));
            text(ko, "basis") == Some(basis.as_str())
        })
        .map(|ko| {
            let name = text(ko, "name").unwrap_or_default().to_string();
            match serde_json::from_value(json_of(ko, "profile")) {
                Ok(p) => Ok((name, p)),
                Err(_) => Err(format!(
                    "source {}: the stored profile of {name} is unreadable",
                    src.name
                )),
            }
        })
        .collect()
}

pub(crate) fn record_snapshot(
    k: &Kernel,
    src: &SourceConfig,
    meta: &ConnectorMetadata,
) -> Result<SnapshotOutcome, String> {
    let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let fingerprint = meta.fingerprint();
    let source_ko = owned(k, src, T_SOURCE)?.into_iter().next();
    let stored_fp = source_ko
        .as_ref()
        .and_then(|ko| text(ko, "fingerprint").map(String::from));
    if stored_fp.as_deref() == Some(fingerprint.as_str()) {
        return Ok(SnapshotOutcome {
            run_koid: None,
            fingerprint,
            changed: false,
            diff: SchemaDiff::default(),
            previous_fingerprint: stored_fp,
        });
    }
    let previous = latest_snapshot(k, src)?;
    let diff = diff_metadata(&previous.clone().unwrap_or_default(), meta);

    let mut refs = meta.references.clone();
    refs.sort_by(|a, b| (&a.from_container, &a.name).cmp(&(&b.from_container, &b.name)));
    write(
        k,
        src,
        T_SOURCE,
        source_ko.as_ref(),
        props_of(&json!({
            "name": src.name,
            "kind": meta.connector_type,
            "label": meta.label,
            "database": src.database,
            "fingerprint": fingerprint,
            "containers": meta.containers.len(),
            "truncated": meta.truncated,
            "version": meta.version,
            "references": serde_json::to_value(&refs).map_err(|e| e.to_string())?,
        })),
        "source schema recorded",
    )?;

    let mut existing = by_name(owned(k, src, T_TABLE)?);
    for c in &meta.containers {
        let hash = container_hash(c);
        let old = existing.remove(&c.name);
        if old.as_ref().and_then(|ko| text(ko, "hash")) == Some(hash.as_str()) {
            // schema unchanged; refresh nothing (row counts are volatile)
            continue;
        }
        write(
            k,
            src,
            T_TABLE,
            old.as_ref(),
            props_of(&json!({
                "source": src.name,
                "name": c.name,
                "hash": hash,
                "container": serde_json::to_value(c).map_err(|e| e.to_string())?,
            })),
            "source table recorded",
        )?;
    }
    if !existing.is_empty() {
        // a container that left the source takes its profile with it
        let mut profiles = by_name(owned(k, src, T_PROFILE)?);
        for (name, gone) in &existing {
            tombstone(k, src, gone, "container no longer in the source")?;
            if let Some(p) = profiles.remove(name) {
                tombstone(k, src, &p, "container no longer in the source")?;
            }
        }
    }

    let run_koid = write(
        k,
        src,
        T_RUN,
        None,
        props_of(&json!({
            "source": src.name,
            "fingerprint": fingerprint,
            "previous": stored_fp,
            "containers": meta.containers.len(),
            "truncated": meta.truncated,
            "diff": serde_json::to_value(&diff).map_err(|e| e.to_string())?,
        })),
        "schema changed",
    )?;
    Ok(SnapshotOutcome {
        run_koid: Some(run_koid),
        fingerprint,
        changed: true,
        diff,
        previous_fingerprint: stored_fp,
    })
}

/// `{fingerprint, containers, truncated, container_names, warnings}` of the last recorded schema, or
/// null; `warnings` says the same of it as the run that recorded it did.
pub(crate) fn last_summary(k: &Kernel, src: &SourceConfig) -> Result<J, String> {
    Ok(match owned(k, src, T_SOURCE)?.into_iter().next() {
        None => J::Null,
        Some(ko) => {
            let tables = owned(k, src, T_TABLE)?;
            let mut entries: Vec<(String, String)> = tables
                .iter()
                .filter_map(|t| text(t, "name").map(|name| (name.to_string(), t.koid.to_hex())))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries.truncate(500);
            let names: Vec<String> = entries.iter().map(|(name, _)| name.clone()).collect();
            let ids: BTreeMap<String, String> = entries.into_iter().collect();
            let seen = ConnectorMetadata {
                containers: tables
                    .iter()
                    .filter_map(|t| serde_json::from_value(json_of(t, "container")).ok())
                    .collect(),
                ..Default::default()
            };
            json!({
                "fingerprint": text(&ko, "fingerprint"),
                "containers": json_of(&ko, "containers"),
                "truncated": json_of(&ko, "truncated"),
                "container_names": names,
                "container_ids": ids,
                "warnings": super::service::warnings(src.kind, &seen),
            })
        }
    })
}

/// The latest recorded schema of the source, rebuilt from its KOs.
pub(crate) fn latest_snapshot(
    k: &Kernel,
    src: &SourceConfig,
) -> Result<Option<ConnectorMetadata>, String> {
    let Some(source_ko) = owned(k, src, T_SOURCE)?.into_iter().next() else {
        return Ok(None);
    };
    let mut containers: Vec<ContainerInfo> = owned(k, src, T_TABLE)?
        .iter()
        .filter_map(|ko| serde_json::from_value(json_of(ko, "container")).ok())
        .collect();
    containers.sort_by(|a, b| a.name.cmp(&b.name));
    let references: Vec<ReferenceInfo> =
        serde_json::from_value(json_of(&source_ko, "references")).unwrap_or_default();
    Ok(Some(ConnectorMetadata {
        connector_type: text(&source_ko, "kind").unwrap_or_default().to_string(),
        label: text(&source_ko, "label").unwrap_or_default().to_string(),
        containers,
        references,
        version: text(&source_ko, "version").map(String::from),
        truncated: matches!(
            source_ko.properties.get("truncated"),
            Some(Value::Bool(true))
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::SourceKind;
    use aikoql_ingestion::{ContainerInfo, FieldInfo, FieldProfile, Provenance, ReferenceInfo};
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
    use aikoql_kernel::{ManualClock, MemoryEngine};
    use std::sync::Arc;

    fn kernel() -> Arc<Kernel> {
        Arc::new(
            Kernel::open(
                Arc::new(MemoryEngine::new()),
                Arc::new(ManualClock::new(10_000)),
                0xBEEF,
            )
            .unwrap(),
        )
    }

    fn src(name: &str, tenant: Option<&str>) -> SourceConfig {
        SourceConfig {
            name: name.into(),
            kind: SourceKind::Sqlite,
            url_env: "PATH".into(),
            url_file: None,
            registered: false,
            database: None,
            tenant: tenant.map(String::from),
            sample_limit: 100,
            max_containers: 500,
            timeout_secs: 5,
            import_max_rows: 100_000,
            profile_max_bytes: 1 << 20,
            exclude: Default::default(),
            reveal: Default::default(),
            admit_reserved: Default::default(),
        }
    }

    fn field(name: &str, ty: &str) -> FieldInfo {
        FieldInfo {
            name: name.into(),
            data_type: ty.into(),
            ..Default::default()
        }
    }

    fn table(name: &str, cols: &[&str]) -> ContainerInfo {
        ContainerInfo {
            name: name.into(),
            fields: cols.iter().map(|c| field(c, "text")).collect(),
            row_count: Some(7),
            ..Default::default()
        }
    }

    fn meta(tables: &[(&str, &[&str])]) -> ConnectorMetadata {
        ConnectorMetadata {
            connector_type: "sqlite".into(),
            label: "crm".into(),
            containers: tables.iter().map(|(n, c)| table(n, c)).collect(),
            ..Default::default()
        }
    }

    fn admin(tenant: Option<&str>) -> crate::Subject {
        let s = crate::Subject::with_roles("test", &["admin"]);
        match tenant {
            Some(t) => s.in_tenant(t),
            None => s,
        }
    }

    fn live(k: &Kernel, ty: &str, tenant: Option<&str>) -> Vec<aikoql_kernel::KnowledgeObject> {
        k.scan_by_type(&admin(tenant), ty)
            .unwrap()
            .into_iter()
            .filter(|ko| ko.metadata.tenant.as_deref() == tenant)
            .collect()
    }

    fn head(k: &Kernel) -> u64 {
        k.journal_head().unwrap().0
    }

    #[test]
    fn an_unreadable_stored_profile_is_an_error_not_a_gap() {
        let k = kernel();
        let s = src("crm", None);
        write(
            &k,
            &s,
            T_PROFILE,
            None,
            // current, so it would be served: unreadable, it is an error
            props_of(&json!({"source": "crm", "name": "orders", "hash": "x",
                "basis": profile_basis(&s, ""), "profile": "garbage"})),
            "test",
        )
        .unwrap();
        let e = latest_profiles(&k, &s).unwrap_err();
        assert!(e.contains("orders"), "{e}");
    }

    #[test]
    fn first_snapshot_writes_a_source_its_tables_and_one_run() {
        let k = kernel();
        let s = src("crm", None);
        let m = meta(&[("customers", &["id", "email"]), ("orders", &["id"])]);
        let o = record_snapshot(&k, &s, &m).unwrap();
        assert!(o.changed && o.run_koid.is_some() && o.previous_fingerprint.is_none());
        assert_eq!(o.fingerprint, m.fingerprint());
        assert_eq!(o.diff.added_containers, ["customers", "orders"]);
        assert_eq!(live(&k, T_SOURCE, None).len(), 1);
        assert_eq!(live(&k, T_TABLE, None).len(), 2);
        assert_eq!(live(&k, T_RUN, None).len(), 1);
    }

    #[test]
    fn upgrade_requires_fresh_discovery_before_serving_legacy_source_rows() {
        let store = Arc::new(MemoryEngine::new());
        let clock = Arc::new(ManualClock::new(10_000));
        let k = Kernel::open(store.clone(), clock.clone(), 42).unwrap();
        let s = src("crm", None);
        let m = meta(&[("customers", &["id"])]);
        record_snapshot(&k, &s, &m).unwrap();
        let old = live(&k, T_TABLE, None)[0].koid;
        let mut legacy = WriteBatch::new();
        for ty in [T_SOURCE, T_TABLE, T_RUN] {
            for ko in live(&k, ty, None) {
                legacy.del([b"ssauth/".as_slice(), ko.koid.as_bytes()].concat());
            }
        }
        legacy.del(b"meta/source_table_trusted_index".to_vec());
        store.write_batch(&legacy).unwrap();
        drop(k);
        let k = Kernel::open(store, clock, 43).unwrap();
        assert!(last_summary(&k, &s).unwrap().is_null());
        assert!(k
            .source_table_koids_page(None, "crm", None, 10)
            .unwrap()
            .koids
            .is_empty());
        assert!(record_snapshot(&k, &s, &m).unwrap().changed);
        let fresh = owned(&k, &s, T_TABLE).unwrap();
        assert_eq!(fresh.len(), 1);
        assert_ne!(fresh[0].koid, old);
        assert_eq!(
            k.source_table_koids_page(None, "crm", None, 10)
                .unwrap()
                .koids,
            vec![fresh[0].koid]
        );
        assert!(k
            .source_schema_history_page(admin(None), &old, None, 10)
            .is_err());
    }

    #[test]
    fn an_identical_snapshot_writes_nothing() {
        let k = kernel();
        let s = src("crm", None);
        let m = meta(&[("customers", &["id"])]);
        record_snapshot(&k, &s, &m).unwrap();
        let before = head(&k);
        // row counts are volatile and not part of the schema
        let mut again = m.clone();
        again.containers[0].row_count = Some(99_999);
        let o = record_snapshot(&k, &s, &again).unwrap();
        assert!(!o.changed && o.run_koid.is_none() && o.diff.is_empty());
        assert_eq!(head(&k), before, "the journal must not move");
    }

    #[test]
    fn a_new_column_bumps_exactly_that_table_and_records_the_diff() {
        let k = kernel();
        let s = src("crm", None);
        record_snapshot(
            &k,
            &s,
            &meta(&[("customers", &["id"]), ("orders", &["id"])]),
        )
        .unwrap();
        let o = record_snapshot(
            &k,
            &s,
            &meta(&[("customers", &["id", "phone"]), ("orders", &["id"])]),
        )
        .unwrap();
        assert!(o.changed && o.previous_fingerprint.is_some());
        assert_eq!(o.diff.changed.len(), 1);
        assert_eq!(o.diff.changed[0].name, "customers");
        assert_eq!(o.diff.changed[0].added_fields, ["phone"]);
        let tables = live(&k, T_TABLE, None);
        let version_of = |n: &str| {
            tables
                .iter()
                .find(|t| t.properties.get("name") == Some(&aikoql_kernel::Value::Text(n.into())))
                .unwrap()
                .version
        };
        assert_eq!((version_of("customers"), version_of("orders")), (2, 1));
        assert_eq!(live(&k, T_RUN, None).len(), 2);
        assert_eq!(
            live(&k, T_SOURCE, None).len(),
            1,
            "the source KO is updated in place"
        );
    }

    #[test]
    fn a_removed_table_is_tombstoned_and_leaves_the_live_set() {
        let k = kernel();
        let s = src("crm", None);
        record_snapshot(&k, &s, &meta(&[("a", &["x"]), ("b", &["x"])])).unwrap();
        let o = record_snapshot(&k, &s, &meta(&[("a", &["x"])])).unwrap();
        assert_eq!(o.diff.removed_containers, ["b"]);
        let names: Vec<String> = live(&k, T_TABLE, None)
            .iter()
            .filter_map(|t| match t.properties.get("name") {
                Some(aikoql_kernel::Value::Text(n)) => Some(n.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["a"]);
        assert!(
            k.scan_heads()
                .unwrap()
                .iter()
                .any(|(_, _, _, st)| *st == crate::LifecycleState::Deleted),
            "history is kept as a tombstone, not erased"
        );
        assert_eq!(
            latest_snapshot(&k, &s).unwrap().unwrap().containers.len(),
            1
        );
    }

    #[test]
    fn latest_snapshot_round_trips_the_schema_and_its_fingerprint() {
        let k = kernel();
        let s = src("crm", None);
        let mut m = meta(&[("customers", &["id", "age"]), ("orders", &["id"])]);
        m.containers[0].fields[1].provenance = Provenance::Observed;
        m.containers[0].fields[1].profile = Some(FieldProfile {
            types: vec!["Int32".into(), "Null".into()],
            presence_ratio: Some(0.91),
            null_ratio: Some(0.04),
            samples: 1000,
            ..Default::default()
        });
        m.containers[0].unique_groups = vec![vec!["id".into()]];
        m.references = vec![ReferenceInfo {
            from_container: "orders".into(),
            from_fields: vec!["id".into()],
            to_container: "customers".into(),
            to_fields: vec!["id".into()],
            name: Some("fk".into()),
        }];
        assert!(latest_snapshot(&k, &s).unwrap().is_none());
        record_snapshot(&k, &s, &m).unwrap();
        let back = latest_snapshot(&k, &s).unwrap().unwrap();
        assert_eq!(back.fingerprint(), m.fingerprint());
        assert_eq!(back.references.len(), 1);
        assert_eq!(
            back.containers
                .iter()
                .find(|c| c.name == "customers")
                .unwrap()
                .fields[1]
                .profile,
            m.containers[0].fields[1].profile
        );
        assert_eq!(
            (back.connector_type.as_str(), back.label.as_str()),
            ("sqlite", "crm")
        );
    }

    #[test]
    fn nothing_stored_contains_the_connection_string_and_hostile_names_round_trip() {
        let k = kernel();
        let s = src("crm", None);
        let hostile = [
            "a\u{0}b",
            "line\nbreak",
            "q\"uote'",
            "💥\u{202e}",
            &"L".repeat(2_000),
            "../x",
            "`;--",
        ];
        let tables: Vec<(&str, &[&str])> = hostile.iter().map(|n| (*n, &["c\u{0}1"][..])).collect();
        record_snapshot(&k, &s, &meta(&tables)).unwrap();
        let back = latest_snapshot(&k, &s).unwrap().unwrap();
        let mut names: Vec<&str> = back.containers.iter().map(|c| c.name.as_str()).collect();
        let mut want = hostile.to_vec();
        names.sort();
        want.sort();
        assert_eq!(names, want, "names must round-trip byte for byte");
        let conn = s.connection().unwrap(); // PATH: stands in for any DSN
        for ty in [T_SOURCE, T_TABLE, T_RUN] {
            for ko in live(&k, ty, None) {
                let dump = format!("{:?}", ko.properties);
                assert!(!dump.contains(&conn), "{ty} stores the connection string");
            }
        }
    }

    #[test]
    fn tenants_are_isolated() {
        let k = kernel();
        record_snapshot(&k, &src("crm", Some("acme")), &meta(&[("a", &["x"])])).unwrap();
        record_snapshot(
            &k,
            &src("crm", Some("globex")),
            &meta(&[("a", &["x"]), ("b", &["x"])]),
        )
        .unwrap();
        record_snapshot(&k, &src("crm", None), &meta(&[("g", &["x"])])).unwrap();
        assert_eq!(live(&k, T_TABLE, Some("acme")).len(), 1);
        assert_eq!(live(&k, T_TABLE, Some("globex")).len(), 2);
        assert_eq!(live(&k, T_TABLE, None).len(), 1);
        assert_eq!(
            latest_snapshot(&k, &src("crm", Some("acme")))
                .unwrap()
                .unwrap()
                .containers
                .len(),
            1
        );
        assert_eq!(
            latest_snapshot(&k, &src("crm", Some("globex")))
                .unwrap()
                .unwrap()
                .containers
                .len(),
            2
        );
        assert_eq!(
            latest_snapshot(&k, &src("crm", None))
                .unwrap()
                .unwrap()
                .containers[0]
                .name,
            "g"
        );
        assert!(
            latest_snapshot(&k, &src("other", Some("acme")))
                .unwrap()
                .is_none(),
            "a different source name has no history"
        );
    }

    #[test]
    fn concurrent_snapshots_do_not_duplicate() {
        let k = kernel();
        let m = meta(&[("a", &["x"]), ("b", &["x"]), ("c", &["x"])]);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (k, m) = (k.clone(), m.clone());
                std::thread::spawn(move || record_snapshot(&k, &src("crm", None), &m).unwrap())
            })
            .collect();
        let outcomes: Vec<SnapshotOutcome> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            outcomes.iter().filter(|o| o.changed).count(),
            1,
            "exactly one writer records the change"
        );
        assert_eq!(live(&k, T_SOURCE, None).len(), 1);
        assert_eq!(live(&k, T_TABLE, None).len(), 3);
        assert_eq!(live(&k, T_RUN, None).len(), 1);
    }

    #[test]
    fn a_2000_table_snapshot_completes_in_bounded_time() {
        let k = kernel();
        let tables: Vec<(String, Vec<&str>)> = (0..2_000)
            .map(|i| (format!("t{i}"), vec!["id", "v"]))
            .collect();
        let m = ConnectorMetadata {
            connector_type: "sqlite".into(),
            label: "crm".into(),
            containers: tables.iter().map(|(n, c)| table(n, c)).collect(),
            ..Default::default()
        };
        let t = std::time::Instant::now();
        record_snapshot(&k, &src("crm", None), &m).unwrap();
        assert!(
            t.elapsed() < std::time::Duration::from_secs(60),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(live(&k, T_TABLE, None).len(), 2_000);
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    #[test]
    fn snapshot_sequence_fuzz_keeps_the_store_equal_to_the_latest_schema() {
        let iters = std::env::var("AIKOQL_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(2_000)
            / 20;
        for seed in 1..=iters.max(20) {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let k = kernel();
            let s = src("crm", None);
            let mut current = meta(&[]);
            let mut runs = 0usize;
            let mut last_fp = None::<String>;
            for step in 0..12 {
                match r.below(5) {
                    0 => current
                        .containers
                        .push(table(&format!("t{}", r.below(8)), &["id"])),
                    1 if !current.containers.is_empty() => {
                        let i = r.below(current.containers.len());
                        current.containers.remove(i);
                    }
                    2 if !current.containers.is_empty() => {
                        let i = r.below(current.containers.len());
                        current.containers[i]
                            .fields
                            .push(field(&format!("c{step}"), "int"));
                    }
                    3 if !current.containers.is_empty() => {
                        let i = r.below(current.containers.len());
                        if let Some(f) = current.containers[i].fields.first_mut() {
                            f.data_type.push('x');
                        }
                    }
                    _ => {}
                }
                // duplicate container names are not a valid schema
                let mut seen = std::collections::BTreeSet::new();
                current.containers.retain(|c| seen.insert(c.name.clone()));
                let o = record_snapshot(&k, &s, &current)
                    .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
                if last_fp.as_deref() != Some(current.fingerprint().as_str()) {
                    assert!(
                        o.changed,
                        "seed {seed} step {step}: a changed schema must be recorded"
                    );
                    runs += 1;
                } else {
                    assert!(
                        !o.changed,
                        "seed {seed} step {step}: an unchanged schema must be a no-op"
                    );
                }
                last_fp = Some(current.fingerprint());
                let tables = live(&k, T_TABLE, None);
                assert_eq!(
                    tables.len(),
                    current.containers.len(),
                    "seed {seed} step {step}: table KOs == containers"
                );
                assert_eq!(live(&k, T_SOURCE, None).len(), 1, "seed {seed}");
                assert_eq!(
                    live(&k, T_RUN, None).len(),
                    runs,
                    "seed {seed}: one run per change"
                );
                let back = latest_snapshot(&k, &s).unwrap().unwrap();
                assert_eq!(
                    back.fingerprint(),
                    current.fingerprint(),
                    "seed {seed} step {step}: stored == current"
                );
            }
        }
    }
}
