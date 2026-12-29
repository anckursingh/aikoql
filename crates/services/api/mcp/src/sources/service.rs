//! `GET /api/v1/sources` (MCP `source_list`) and `POST /api/v1/sources/discover`.

use super::introspect::{introspect_source, profile_ceiling, profile_source, Mode};
use super::{args_obj, audit, find_source, name_arg, store, tenant_arg, INVALID};
use crate::{json, Kernel, J, KOID};

/// `GET /api/v1/sources`: the sources of the request's tenant with their last run.
pub(crate) fn tool_sources_list(k: &Kernel, args: &J) -> Result<J, String> {
    let empty = serde_json::Map::new();
    let o = if args.is_null() {
        &empty
    } else {
        args_obj(args)?
    };
    let tenant = tenant_arg(o)?;
    let registered: std::collections::BTreeMap<String, u64> =
        super::registry::registrations_for(k, tenant.as_deref())?
            .into_iter()
            .filter(|(s, _)| s.tenant == tenant)
            .map(|(s, v)| (s.name, v))
            .collect();
    let in_file: std::collections::BTreeSet<String> = super::from_file()
        .into_iter()
        .filter(|s| s.tenant == tenant)
        .map(|s| s.name)
        .collect();
    let mut out = Vec::new();
    for s in super::configured(k, tenant.as_deref())?
        .into_iter()
        .filter(|s| s.tenant == tenant)
    {
        // the file's entry wins a name both give
        let version = (!in_file.contains(&s.name))
            .then(|| registered.get(&s.name).copied())
            .flatten();
        let connection_meta = s
            .url_file
            .as_deref()
            .and_then(super::direct_connect::load_meta_for_url_file);
        out.push(json!({
            "name": s.name,
            "kind": s.kind.as_str(),
            "tenant": s.tenant,
            "database": s.database,
            "origin": if version.is_some() { "registered" } else { "config" },
            "version": version,
            // how the secret is referenced, never where or what it is
            "secret": if s.url_file.is_some() { "file" } else { "env" },
            "connection_meta": connection_meta,
            "sample_limit": s.sample_limit,
            "max_containers": s.max_containers,
            "timeout_secs": s.timeout_secs,
            "import_max_rows": s.import_max_rows,
            "profile_max_bytes": s.profile_max_bytes,
            "last": store::last_summary(k, &s)?,
        }));
    }
    Ok(J::Array(out))
}

/// A bounded catalog of recorded source tables, including heads that were tombstoned.
/// The cursor advances through this source's provenance-checked index, not another source's KOs.
pub(crate) fn tool_source_schema_tables(k: &Kernel, args: &J) -> Result<J, String> {
    let o = args_obj(args)?;
    let tenant = tenant_arg(o)?;
    let source = name_arg(o.get("source"), "source")?;
    // Recorded history outlives an active registration. The provenance-checked index and
    // per-row read authorization below determine which tables this caller may inspect.
    let legacy = match o.get("legacy") {
        None | Some(J::Null) => false,
        Some(J::Bool(v)) => *v,
        _ => return Err("bad legacy: use a boolean".into()),
    };
    let limit = match o.get("limit") {
        None | Some(J::Null) => 20,
        Some(v) => v.as_u64().ok_or("bad limit: use 1–100")?,
    };
    if !(1..=100).contains(&limit) {
        return Err("bad limit: use 1–100".into());
    }
    let after = match o.get("after") {
        None | Some(J::Null) => None,
        Some(J::String(s)) => Some(KOID::from_hex(s).map_err(|_| "bad after")?),
        _ => return Err("bad after".into()),
    };
    let mut subject = crate::session::subject_of(args);
    subject.tenant = tenant.clone();
    // Both catalogs must refuse a deployed type-wide Read Deny before probing
    // even an empty index; otherwise error vs empty is an existence signal.
    k.authorize_source_schema_catalog(&subject, tenant.as_deref())
        .map_err(|_| "schema table catalog unavailable".to_string())?;
    if legacy {
        // The old tenant/type index contains dropped heads as well as live ones.
        // Each call examines at most limit + 1 entries of this tenant, even when
        // most belong to another source or have connector provenance now.
        let page = k
            .tenant_type_koids_after_page(
                tenant.as_deref(),
                store::T_TABLE,
                after.as_ref(),
                limit as usize + 1,
            )
            .map_err(|e| e.to_string())?;
        // Check the lookahead too. A denied or missing row must not become a
        // KOID cursor, a count signal, or a successful empty page.
        let mut readable = Vec::with_capacity(page.koids.len());
        for id in page.koids {
            let ko = k
                .get(subject.clone(), &id)
                .map_err(|_| "legacy schema catalog unavailable".to_string())?;
            if ko.metadata.tenant != tenant {
                return Err("legacy schema catalog unavailable".into());
            }
            if ko.metadata.type_name != store::T_TABLE {
                // A pre-upgrade retype can leave an old type-index entry. It
                // still consumes one bounded slot and advances the cursor.
                readable.push((id, None));
                continue;
            }
            let trusted = k
                .source_schema_trust_version(&id)
                .map_err(|e| e.to_string())?
                .is_some();
            let entry = match (ko.properties.get("source"), ko.properties.get("name")) {
                (Some(crate::Value::Text(recorded_source)), Some(crate::Value::Text(name)))
                    if !trusted && recorded_source == &source =>
                {
                    Some((
                        name.clone(),
                        ko.lifecycle.state == crate::LifecycleState::Deleted,
                    ))
                }
                _ => None,
            };
            readable.push((id, entry));
        }
        let has_more = readable.len() > limit as usize;
        let mut tables = Vec::new();
        let mut next_after = None;
        for (id, entry) in readable.into_iter().take(limit as usize) {
            next_after = Some(id.to_hex());
            if let Some((name, deleted)) = entry {
                tables.push(json!({"koid": id.to_hex(), "name": name,
                    "deleted": deleted,
                    "provenance": "legacy_unverified"}));
            }
        }
        return Ok(json!({"tables": tables,
            "next_after": if has_more { next_after } else { None },
            "provenance": "legacy_unverified"}));
    }
    let page = k
        .source_table_koids_page(
            tenant.as_deref(),
            &source,
            after.as_ref(),
            limit as usize + 1,
        )
        .map_err(|e| e.to_string())?;
    // Validate the lookahead before it influences next_after. All entries in
    // this source-specific index must still have connector provenance and the
    // fixed discovery security descriptor.
    let mut readable = Vec::with_capacity(page.koids.len());
    for id in page.koids {
        let ko = k
            .get(subject.clone(), &id)
            .map_err(|_| "schema table catalog unavailable".to_string())?;
        let trusted_from = k
            .source_schema_trust_version(&id)
            .map_err(|_| "schema table catalog unavailable".to_string())?;
        let Some(crate::Value::Text(name)) = ko.properties.get("name") else {
            return Err("schema table catalog unavailable".into());
        };
        if ko.metadata.type_name != store::T_TABLE
            || ko.metadata.tenant != tenant
            || ko.security.owner != "system"
            || !ko.security.acl.is_empty()
            || ko.security.classification.is_some()
            || !trusted_from.is_some_and(|version| ko.version >= version)
            || !matches!(ko.properties.get("source"), Some(crate::Value::Text(s)) if s == &source)
        {
            return Err("schema table catalog unavailable".into());
        }
        readable.push((
            id,
            name.clone(),
            ko.lifecycle.state == crate::LifecycleState::Deleted,
        ));
    }
    let has_more = readable.len() > limit as usize;
    let mut tables = Vec::new();
    let mut next_after = None;
    for (id, name, deleted) in readable.into_iter().take(limit as usize) {
        next_after = Some(id.to_hex());
        tables.push(json!({"koid": id.to_hex(), "name": name, "deleted": deleted}));
    }
    Ok(json!({"tables": tables, "next_after": if has_more { next_after } else { None }}))
}

/// A source-table's newest-first version page or one exact commit-timestamp read.
/// The object ID comes from the source card, and the kernel checks both current and
/// historical read access. No all-versions scan is used.
pub(crate) fn tool_source_schema_history(k: &Kernel, args: &J) -> Result<J, String> {
    let o = args_obj(args)?;
    let tenant = tenant_arg(o)?;
    let legacy = match o.get("legacy") {
        None | Some(J::Null) => false,
        Some(J::Bool(v)) => *v,
        _ => return Err("bad legacy: use a boolean".into()),
    };
    let hex = o.get("koid").and_then(J::as_str).ok_or("missing koid")?;
    let id = KOID::from_hex(hex).map_err(|_| "bad koid")?;
    let opt_number = |key| -> Result<Option<u64>, String> {
        match o.get(key) {
            None | Some(J::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("bad {key}: a whole number")),
        }
    };
    let limit = opt_number("limit")?.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err("bad limit: use 1–100".into());
    }
    let stamp = |key| -> Result<Option<u64>, String> {
        match o.get(key) {
            None | Some(J::Null) => Ok(None),
            Some(J::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s
                .parse::<u64>()
                .map(Some)
                .map_err(|_| format!("bad {key}: a commit timestamp")),
            _ => Err(format!("bad {key}: a decimal timestamp string")),
        }
    };
    let before = stamp("before")?;
    let at = stamp("at")?;
    if before.is_some() && at.is_some() {
        return Err("choose before or at".into());
    }
    let mut subject = crate::session::subject_of(args);
    subject.tenant = tenant.clone();
    let head = k
        .get(subject.clone(), &id)
        .map_err(|_| "schema history not found")?;
    if head.metadata.type_name != store::T_TABLE || head.metadata.tenant != tenant {
        return Err("schema history not found".into());
    }
    let source = head
        .properties
        .get("source")
        .and_then(|v| match v {
            crate::Value::Text(s) => Some(s.as_str()),
            _ => None,
        })
        .ok_or("schema history not found")?;
    // The head and version-page reads authorize this recorded source. A removed registration
    // does not erase its schema history or make historical reads depend on registry health.
    if let Some(ts) = at {
        let before = ts.checked_add(1);
        let (mut versions, _) = if legacy {
            k.legacy_source_schema_history_page(subject, &id, source, before, 1)
        } else {
            k.source_schema_history_page(subject, &id, before, 1)
        }
        .map_err(|_| "schema history not found")?;
        let Some((found, version)) = versions.pop() else {
            return Err("schema history not found".into());
        };
        if found != ts
            || version.metadata.type_name != store::T_TABLE
            || version.metadata.tenant != tenant
        {
            return Err("schema history not found".into());
        }
        let mut answer = json!({"koid": id.to_hex(), "object": crate::helpers::ko_json(&version)});
        if legacy {
            answer["provenance"] = json!("legacy_unverified");
        }
        return Ok(answer);
    }
    let (page, next) = if legacy {
        k.legacy_source_schema_history_page(subject, &id, source, before, limit as usize)
    } else {
        k.source_schema_history_page(subject, &id, before, limit as usize)
    }
    .map_err(|e| e.to_string())?;
    let versions: Vec<J> = page
        .into_iter()
        .map(|(ts, ko)| {
            json!({
                "version": ko.version, "commit_ts": ts.to_string(),
                "name": ko.properties.get("name").map(crate::helpers::value_to_json),
                "hash": ko.properties.get("hash").map(crate::helpers::value_to_json),
            })
        })
        .collect();
    let mut answer = json!({"koid": id.to_hex(), "versions": versions, "next_before": next.map(|ts| ts.to_string())});
    if legacy {
        answer["provenance"] = json!("legacy_unverified");
    }
    Ok(answer)
}

/// `POST /api/v1/sources/discover {source, mode?, tenant?}`.
pub(crate) fn tool_sources_discover(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let result = discover(k, args);
    match &result {
        Ok(r) => audit(
            db_path,
            args,
            "discovered",
            &format!(
                "source={} changed={}{} ms={} fp={}{}",
                r["source"].as_str().unwrap_or(""),
                r["changed"],
                match (r.get("rows_read"), r.get("bytes_read")) {
                    (Some(rows), Some(bytes)) => format!(" rows={rows} bytes={bytes}"),
                    _ => String::new(),
                },
                r["duration_ms"],
                r["fingerprint"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(12)
                    .collect::<String>(),
                match r.get("links") {
                    Some(l) => format!(
                        " links={}/{}/{}",
                        l["verified"], l["unverified"], l["rejected"]
                    ),
                    None => String::new(),
                }
            ),
        ),
        Err(e) => audit(
            db_path,
            args,
            "error",
            &format!(
                "source={} reason={}",
                args.get("source").and_then(|s| s.as_str()).unwrap_or("?"),
                e.chars().take(60).collect::<String>()
            ),
        ),
    }
    result
}

fn discover(k: &Kernel, args: &J) -> Result<J, String> {
    let o = args_obj(args)?;
    let name = name_arg(o.get("source"), "source")?;
    let tenant = tenant_arg(o)?;
    // None: profile mode
    let mode = match o.get("mode") {
        None | Some(J::Null) => Some(Mode::Schema),
        Some(J::String(m)) if m == "schema" => Some(Mode::Schema),
        Some(J::String(m)) if m == "sample" => Some(Mode::Sample),
        Some(J::String(m)) if m == "profile" => None,
        _ => {
            return Err(format!(
                "{INVALID}mode must be \"schema\", \"sample\" or \"profile\""
            ))
        }
    };
    if mode.is_some() && o.get("budget").is_some_and(|b| !b.is_null()) {
        return Err(format!("{INVALID}budget applies to mode \"profile\" only"));
    }
    let src = find_source(k, &name, tenant.as_deref())?;
    let started = std::time::Instant::now();
    let (meta, profiles) = match mode {
        Some(mode) => (introspect_source(&src, mode)?, None),
        None => {
            let (meta, profiles) =
                profile_source(&src, budget_arg(o.get("budget"), &src)?, k.clock_now())?;
            (meta, Some(profiles))
        }
    };
    let out = store::record_snapshot(k, &src, &meta)?;
    let mut reply = json!({
        "source": src.name,
        "changed": out.changed,
        "fingerprint": out.fingerprint,
        "previous_fingerprint": out.previous_fingerprint,
        "run_koid": out.run_koid,
        "diff": serde_json::to_value(&out.diff).map_err(|e| e.to_string())?,
        "containers": meta.containers.len(),
        "references": meta.references.len(),
        "truncated": meta.truncated,
        "version": meta.version,
        "warnings": warnings(src.kind, &meta),
    });
    // checked on every discover, changed or not: a drift a crash kept from being recorded, or one
    // that predates the published ontology, is recorded the next time
    let ctx = aikoql_kernel::KnowledgeContext::new(crate::session::subject_of(args));
    reply["drift"] = super::proposals::record_drift(k, &ctx, tenant.as_deref())?;
    let (mut rows, mut bytes) = (0u64, 0u64);
    if let Some(p) = &profiles {
        let written = store::record_profiles(k, &src, p)?;
        for c in p.containers.values() {
            rows = rows.saturating_add(c.profile.rows_read);
            bytes = bytes.saturating_add(c.profile.bytes_read.unwrap_or(0));
        }
        reply["profiled"] = json!(p.containers.len());
        reply["profiles_written"] = json!(written);
        reply["unmatched_exclude"] = json!(p.unmatched_exclude);
        reply["rows_read"] = json!(rows);
        reply["bytes_read"] = json!(bytes);
        if let Some(r) = &p.links {
            let written = store::record_links(k, &src, &out.fingerprint, r)?;
            let v = &r.verified;
            let unverified = v
                .links
                .iter()
                .filter(|l| {
                    l.detail
                        .as_ref()
                        .is_some_and(|d| d.status == aikoql_ingestion::LinkStatus::Unverified)
                })
                .count();
            reply["links"] = json!({
                "verified": v.links.len() - unverified,
                "unverified": unverified,
                "rejected": v.rejected.len(),
                "junctions": v.junctions.len(),
                "candidates_cut": r.candidates_cut,
                "recovery_limited": r.recovery_limited,
                "kept_cut": r.kept_cut,
                "probes": v.probes,
                "probes_cut": v.probes_cut,
                "written": written,
            });
            crate::observability::record_source_links(
                [
                    (v.links.len() - unverified) as u64,
                    unverified as u64,
                    v.rejected.len() as u64,
                ],
                v.probes as u64,
            );
        }
    }
    let elapsed = started.elapsed();
    reply["duration_ms"] = json!(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
    let mode = match mode {
        Some(Mode::Schema) => "schema",
        Some(Mode::Sample) => "sample",
        None => "profile",
    };
    crate::observability::record_source_discovery(mode, rows, bytes, elapsed);
    Ok(reply)
}

/// A profile budget `{rows?, bytes?, ms?}`: each a whole number from 1 to the source's own limit, which
/// fills in what the caller leaves out. A caller can only ask for less than the operator allows.
fn budget_arg(
    v: Option<&J>,
    src: &super::SourceConfig,
) -> Result<aikoql_ingestion::ProfileBudget, String> {
    let mut b = profile_ceiling(src);
    let Some(v) = v.filter(|v| !v.is_null()) else {
        return Ok(b);
    };
    let o = v
        .as_object()
        .ok_or_else(|| format!("{INVALID}budget must be an object of rows, bytes and ms"))?;
    for (key, value) in o {
        let slot = match key.as_str() {
            "rows" => &mut b.rows,
            "bytes" => &mut b.bytes,
            "ms" => &mut b.ms,
            _ => return Err(format!("{INVALID}budget takes rows, bytes and ms only")),
        };
        let max = *slot;
        *slot = value
            .as_u64()
            .filter(|n| (1..=max).contains(n))
            .ok_or_else(|| format!("{INVALID}budget.{key} must be 1-{max} (the source's limit)"))?;
    }
    Ok(b)
}

/// `POST /api/v1/sources/profiles {source, tenant?}`: the profiles the last profile run stored.
pub(crate) fn tool_sources_profiles(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let result = (|| -> Result<J, String> {
        let o = args_obj(args)?;
        let name = name_arg(o.get("source"), "source")?;
        let src = find_source(k, &name, tenant_arg(o)?.as_deref())?;
        let profiles = store::latest_profiles(k, &src)?;
        Ok(json!({"source": src.name, "profiles": profiles}))
    })();
    let source = args.get("source").and_then(|s| s.as_str()).unwrap_or("?");
    match &result {
        Ok(r) => audit(
            db_path,
            args,
            "read",
            &format!(
                "source={source} profiles={}",
                r["profiles"].as_object().map_or(0, |m| m.len())
            ),
        ),
        Err(e) => audit(
            db_path,
            args,
            "error",
            &format!(
                "source={source} reason={}",
                e.chars().take(60).collect::<String>()
            ),
        ),
    }
    result
}

/// What the caller should know about a discovery that still succeeded: indexes the source's user may not
/// read (reported as unknown, not as none), and field lists cut at the field maximum.
pub(super) fn warnings(
    kind: super::SourceKind,
    meta: &aikoql_ingestion::ConnectorMetadata,
) -> Vec<String> {
    let count = |n: usize| format!("{n} container{}", if n == 1 { "" } else { "s" });
    let list = |names: &[&str]| {
        let more = if names.len() > 10 { ", ..." } else { "" };
        format!("{}{more}", names[..names.len().min(10)].join(", "))
    };
    let mut by_reason: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for c in &meta.containers {
        if let Some(why) = &c.indexes_unknown {
            by_reason.entry(why).or_default().push(&c.name);
        }
    }
    let hint = match kind {
        super::SourceKind::Clickhouse => {
            "; grant the source's user SELECT ON system.data_skipping_indices to see them"
        }
        super::SourceKind::Neo4j => {
            "; let the source's role run SHOW INDEXES and SHOW CONSTRAINTS (Neo4j 4.3+) to see them"
        }
        _ => "",
    };
    let mut out: Vec<String> = by_reason
        .into_iter()
        .map(|(why, names)| {
            format!(
                "indexes of {} are unknown ({why}): {}{hint}",
                count(names.len()),
                list(&names)
            )
        })
        .collect();
    let cut: Vec<&str> = meta
        .containers
        .iter()
        .filter(|c| c.fields_truncated)
        .map(|c| c.name.as_str())
        .collect();
    if !cut.is_empty() {
        out.push(format!(
            "fields of {} were cut to the first fields by name; the rest are unknown: {}",
            count(cut.len()),
            list(&cut)
        ));
    }
    out
}

#[cfg(test)]
mod pr16_history_tests {
    use super::{tool_sources_discover, tool_sources_list};
    use crate::sources::testkit::{conn, kernel, make, sqlite_source, tmp_db};
    use crate::sources::with_test_sources;
    use aikoql_ingestion::{ConnectorMetadata, ContainerInfo, FieldInfo};
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
    use aikoql_kernel::{ManualClock, MemoryEngine};
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn catalog_is_source_scoped_and_refuses_caller_built_table_objects() {
        let db_a = tmp_db("pr16-catalog-a");
        let db_b = tmp_db("pr16-catalog-b");
        for i in 0..105 {
            make(
                &db_a,
                &format!("CREATE TABLE many_{i:03} (id INTEGER PRIMARY KEY);"),
            );
        }
        make(&db_b, "CREATE TABLE only_b (id INTEGER PRIMARY KEY);");
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![sqlite_source("many", None), sqlite_source("few", None)],
            vec![("many".into(), conn(&db_a)), ("few".into(), conn(&db_b))],
            || {
                let k = kernel();
                let mut fake_request = crate::RememberRequest::create(
                    crate::Subject::new("caller"),
                    crate::Metadata {
                        type_name: super::store::T_TABLE.into(),
                        tenant: None,
                        schema_version: 1,
                        tags: vec![],
                    },
                );
                fake_request
                    .properties
                    .insert("source".into(), crate::Value::Text("few".into()));
                fake_request
                    .properties
                    .insert("name".into(), crate::Value::Text("rogue".into()));
                assert!(matches!(
                    k.remember(fake_request),
                    Err(aikoql_kernel::KError::InvalidObject(_))
                ));
                tool_sources_discover(&k, &json!({"source":"many"}), "x").unwrap();
                tool_sources_discover(&k, &json!({"source":"few"}), "x").unwrap();
                let page = super::tool_source_schema_tables(
                    &k,
                    &json!({"source":"few", "subject":"admin", "roles":["admin"], "limit":1}),
                )
                .unwrap();
                assert_eq!(page["tables"][0]["name"], "only_b");
                assert!(
                    page["next_after"].is_null(),
                    "unrelated tables must not consume this page: {page}"
                );
            },
        );
    }

    #[test]
    fn recorded_table_catalog_pages_past_live_summary_and_retains_dropped_tables() {
        let db = tmp_db("pr16-schema-catalog");
        for i in 0..105 {
            make(
                &db,
                &format!("CREATE TABLE table_{i:03} (id INTEGER PRIMARY KEY);"),
            );
        }
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![sqlite_source("crm", None)],
            vec![("crm".into(), conn(&db))],
            || {
                let k = kernel();
                tool_sources_discover(&k, &json!({"source":"crm"}), "x").unwrap();
                make(&db, "DROP TABLE table_000;");
                tool_sources_discover(&k, &json!({"source":"crm"}), "x").unwrap();
                let mut after: Option<String> = None;
                let mut found = Vec::new();
                loop {
                    let mut args =
                        json!({"source":"crm", "subject":"admin", "roles":["admin"], "limit":20});
                    if let Some(cursor) = after {
                        args["after"] = json!(cursor);
                    }
                    let page = super::tool_source_schema_tables(&k, &args).unwrap();
                    found.extend(page["tables"].as_array().unwrap().iter().cloned());
                    after = page["next_after"].as_str().map(str::to_owned);
                    if after.is_none() {
                        break;
                    }
                }
                assert_eq!(found.len(), 105);
                assert!(found
                    .iter()
                    .any(|t| t["name"] == "table_000" && t["deleted"] == true));
                assert!(found.iter().any(|t| t["name"] == "table_104"));
                assert!(super::tool_source_schema_tables(
                    &k,
                    &json!({"source":"crm", "subject":"admin", "roles":["admin"], "limit":101})
                )
                .is_err());
            },
        );
    }

    #[test]
    fn source_cards_expose_authorized_table_history_in_bounded_pages() {
        let db = tmp_db("pr16-schema-history");
        make(&db, "CREATE TABLE customers (id INTEGER PRIMARY KEY);");
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![sqlite_source("crm", None)],
            vec![("crm".into(), conn(&db))],
            || {
                let k = kernel();
                tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
                let listed = tool_sources_list(&k, &json!({})).unwrap();
                let table = listed[0]["last"]["container_ids"]["customers"]
                    .as_str()
                    .expect("Studio must receive the table object ID");
                let first = super::tool_source_schema_history(
                    &k,
                    &json!({"koid": table, "subject": "admin", "roles": ["admin"], "limit": 1}),
                )
                .unwrap();
                assert_eq!(first["versions"].as_array().unwrap().len(), 1);
                assert_eq!(first["versions"][0]["version"], 1);
                make(&db, "ALTER TABLE customers ADD COLUMN email TEXT;");
                tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
                let newest = super::tool_source_schema_history(
                    &k,
                    &json!({"koid": table, "subject": "admin", "roles": ["admin"], "limit": 1}),
                )
                .unwrap();
                assert_eq!(newest["versions"][0]["version"], 2);
                let before = newest["next_before"].as_str().expect("a next page");
                let older = super::tool_source_schema_history(&k, &json!({"koid": table, "subject": "admin", "roles": ["admin"], "limit": 1, "before": before})).unwrap();
                assert_eq!(older["versions"][0]["version"], 1);
                assert!(older["next_before"].is_null());
                let exact = super::tool_source_schema_history(&k, &json!({"koid": table, "subject": "admin", "roles": ["admin"], "at": older["versions"][0]["commit_ts"]})).unwrap();
                assert_eq!(exact["object"]["version"], 1);
                make(&db, "DROP TABLE customers;");
                tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
                let removed = super::tool_source_schema_history(
                    &k,
                    &json!({"koid": table, "subject": "admin", "roles": ["admin"], "limit": 2}),
                )
                .unwrap();
                assert_eq!(removed["versions"][0]["version"], 2);
                assert_eq!(removed["versions"].as_array().unwrap().len(), 1);
                let removed_cursor = removed["next_before"]
                    .as_str()
                    .expect("tombstone page continues");
                let before_delete = super::tool_source_schema_history(
                    &k,
                    &json!({"koid": table, "subject": "admin", "roles": ["admin"], "limit": 2, "before": removed_cursor}),
                )
                .unwrap();
                assert_eq!(before_delete["versions"][0]["version"], 1);
                assert!(super::tool_source_schema_history(&k, &json!({"koid": table, "tenant": "other", "subject": "admin", "roles": ["admin"]})).is_err());
                assert!(super::tool_source_schema_history(
                    &k,
                    &json!({"koid": table, "subject": "admin", "roles": ["admin"], "limit": 101})
                )
                .is_err());
            },
        );
    }

    #[test]
    fn legacy_source_history_is_read_only_unverified_and_survives_rediscovery() {
        let _serial = crate::http::ontology_serial();
        let source = sqlite_source("crm", Some("t1"));
        with_test_sources(vec![source.clone()], vec![], || {
            let engine = Arc::new(MemoryEngine::new());
            let clock = Arc::new(ManualClock::new(10_000));
            let k = crate::Kernel::open(engine.clone(), clock.clone(), 42).unwrap();
            let metadata = ConnectorMetadata {
                connector_type: "sqlite".into(),
                label: "crm".into(),
                containers: vec![ContainerInfo {
                    name: "customers".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            super::store::record_snapshot(&k, &source, &metadata).unwrap();
            let old = k
                .scan_by_type(
                    &crate::Subject::with_roles("admin", &["admin"]),
                    super::store::T_TABLE,
                )
                .unwrap()[0]
                .koid;
            let mut changed_metadata = metadata.clone();
            changed_metadata.containers[0].fields.push(FieldInfo {
                name: "email".into(),
                data_type: "text".into(),
                ..Default::default()
            });
            super::store::record_snapshot(&k, &source, &changed_metadata).unwrap();
            let mut dropped_metadata = changed_metadata.clone();
            dropped_metadata.containers.clear();
            super::store::record_snapshot(&k, &source, &dropped_metadata).unwrap();
            let mut strip = WriteBatch::new();
            strip.del([b"ssauth/".as_slice(), old.as_bytes()].concat());
            for ty in [
                super::store::T_SOURCE,
                super::store::T_TABLE,
                super::store::T_RUN,
            ] {
                for ko in k
                    .scan_by_type(&crate::Subject::with_roles("admin", &["admin"]), ty)
                    .unwrap()
                {
                    strip.del([b"ssauth/".as_slice(), ko.koid.as_bytes()].concat());
                }
            }
            strip.del(b"meta/source_table_trusted_index".to_vec());
            engine.write_batch(&strip).unwrap();
            drop(k);
            let k = crate::Kernel::open(engine, clock, 43).unwrap();

            let legacy = json!({"source":"crm", "tenant":"t1", "legacy":true, "subject":"admin", "roles":["admin"]});
            let page = super::tool_source_schema_tables(&k, &legacy).unwrap();
            assert_eq!(page["tables"][0]["koid"], old.to_hex());
            assert_eq!(page["tables"][0]["provenance"], "legacy_unverified");
            assert_eq!(page["tables"][0]["deleted"], true);
            assert!(super::tool_source_schema_tables(
                &k,
                &json!({"source":"crm", "tenant":"t1", "subject":"admin", "roles":["admin"]})
            )
            .unwrap()["tables"]
                .as_array()
                .unwrap()
                .is_empty());
            let history = super::tool_source_schema_history(
                &k,
                &json!({"koid":old.to_hex(), "tenant":"t1", "legacy":true, "subject":"admin", "roles":["admin"]}),
            )
            .unwrap();
            assert_eq!(history["versions"][0]["version"], 2);
            assert_eq!(history["versions"][1]["version"], 1);
            assert_eq!(history["provenance"], "legacy_unverified");
            let exact = super::tool_source_schema_history(&k, &json!({"koid":old.to_hex(), "tenant":"t1", "legacy":true, "subject":"admin", "roles":["admin"], "at":history["versions"][1]["commit_ts"]})).unwrap();
            assert_eq!(exact["object"]["version"], 1);
            assert!(super::tool_source_schema_history(
                &k,
                &json!({"koid":old.to_hex(), "tenant":"t1", "subject":"admin", "roles":["admin"]})
            )
            .is_err());
            assert!(super::tool_source_schema_history(&k, &json!({"koid":old.to_hex(), "tenant":"other", "legacy":true, "subject":"admin", "roles":["admin"]})).is_err());

            let changed = super::store::record_snapshot(&k, &source, &metadata).unwrap();
            assert!(changed.changed);
            let trusted = super::tool_source_schema_tables(
                &k,
                &json!({"source":"crm", "tenant":"t1", "subject":"admin", "roles":["admin"]}),
            )
            .unwrap();
            assert_ne!(trusted["tables"][0]["koid"], old.to_hex());
            assert_eq!(
                super::tool_source_schema_tables(&k, &legacy).unwrap()["tables"][0]["koid"],
                old.to_hex()
            );
        });
    }

    #[test]
    fn legacy_catalog_pages_past_other_sources_without_cross_tenant_rows() {
        let _serial = crate::http::ontology_serial();
        let source = sqlite_source("crm", Some("t1"));
        let other = sqlite_source("other", Some("t1"));
        let foreign = sqlite_source("foreign", Some("t2"));
        with_test_sources(
            vec![source.clone(), other.clone(), foreign.clone()],
            vec![],
            || {
                let engine = Arc::new(MemoryEngine::new());
                let clock = Arc::new(ManualClock::new(10_000));
                let k = crate::Kernel::open(engine.clone(), clock.clone(), 42).unwrap();
                let metadata = |name: &str, count: usize| ConnectorMetadata {
                    connector_type: "sqlite".into(),
                    label: name.into(),
                    containers: (0..count)
                        .map(|n| ContainerInfo {
                            name: format!("table_{n:03}"),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                };
                super::store::record_snapshot(&k, &other, &metadata("other", 21)).unwrap();
                super::store::record_snapshot(&k, &source, &metadata("crm", 1)).unwrap();
                super::store::record_snapshot(&k, &foreign, &metadata("foreign", 1)).unwrap();
                let mut strip = WriteBatch::new();
                for ko in k
                    .scan_by_type(
                        &crate::Subject::with_roles("admin", &["admin"]),
                        super::store::T_TABLE,
                    )
                    .unwrap()
                {
                    strip.del([b"ssauth/".as_slice(), ko.koid.as_bytes()].concat());
                }
                strip.del(b"meta/source_table_trusted_index".to_vec());
                engine.write_batch(&strip).unwrap();
                drop(k);
                let k = crate::Kernel::open(engine, clock, 43).unwrap();
                let first = super::tool_source_schema_tables(&k, &json!({"source":"crm", "tenant":"t1", "legacy":true, "subject":"admin", "roles":["admin"], "limit":20})).unwrap();
                assert!(first["tables"].as_array().unwrap().is_empty());
                let cursor = first["next_after"]
                    .as_str()
                    .expect("another tenant-local page");
                let second = super::tool_source_schema_tables(&k, &json!({"source":"crm", "tenant":"t1", "legacy":true, "subject":"admin", "roles":["admin"], "limit":20, "after":cursor})).unwrap();
                assert_eq!(second["tables"].as_array().unwrap().len(), 1);
                assert_eq!(second["tables"][0]["name"], "table_000");
                assert!(second["next_after"].is_null());
            },
        );
    }

    #[test]
    fn legacy_catalog_skips_a_pre_upgrade_retyped_head_after_restart() {
        let _serial = crate::http::ontology_serial();
        let source = sqlite_source("crm", Some("t1"));
        with_test_sources(vec![source.clone()], vec![], || {
            let db = tmp_db("pr16-legacy-retype-v2").with_extension("aikoql");
            let engine = Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).unwrap());
            let clock = Arc::new(ManualClock::new(10_000));
            let k = crate::Kernel::open(engine.clone(), clock.clone(), 42).unwrap();
            let mut reader = crate::Subject::with_roles("admin", &["admin"]);
            reader.tenant = Some("t1".into());
            let stale = k
                .remember(crate::RememberRequest::create(
                    reader.clone(),
                    crate::Metadata {
                        type_name: "note".into(),
                        tenant: Some("t1".into()),
                        schema_version: 1,
                        tags: vec![],
                    },
                ))
                .unwrap()
                .koid;
            let metadata = ConnectorMetadata {
                connector_type: "sqlite".into(),
                label: "crm".into(),
                containers: vec![ContainerInfo {
                    name: "customers".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            super::store::record_snapshot(&k, &source, &metadata).unwrap();
            let table = k.scan_by_type(&reader, super::store::T_TABLE).unwrap()[0].koid;
            // A prior release kept this type-index entry when a table head was
            // retyped. Seed that persisted state, then reopen as an upgrade.
            let repo = aikoql_kernel::storage::repository::KnowledgeRepository::new(engine.clone());
            let mut prior = WriteBatch::new();
            repo.write_type_index(&mut prior, Some("t1"), super::store::T_TABLE, &stale);
            prior.del([b"ssauth/".as_slice(), table.as_bytes()].concat());
            prior.del(b"meta/source_table_trusted_index".to_vec());
            engine.write_batch(&prior).unwrap();
            drop(k);
            drop(repo);
            drop(engine);
            let reopened = Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).unwrap());
            let k = crate::Kernel::open(reopened, clock, 43).unwrap();
            let mut after: Option<String> = None;
            let mut found = Vec::new();
            for _ in 0..3 {
                let mut args = json!({"source":"crm", "tenant":"t1", "legacy":true,
                    "subject":"admin", "roles":["admin"], "limit":1});
                if let Some(cursor) = after.as_ref() {
                    args["after"] = json!(cursor);
                }
                let page = super::tool_source_schema_tables(&k, &args).unwrap();
                found.extend(page["tables"].as_array().unwrap().iter().cloned());
                after = page["next_after"].as_str().map(str::to_owned);
                if after.is_none() {
                    break;
                }
            }
            assert!(
                after.is_none(),
                "bounded cursor must finish after stale entry"
            );
            assert_eq!(found.len(), 1);
            assert_eq!(found[0]["koid"], table.to_hex());
            assert_eq!(found[0]["provenance"], "legacy_unverified");
            drop(k);
            std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;
    use crate::sources::testkit::*;
    use crate::sources::{with_test_sources, SourceConfig, INVALID};
    use aikoql_kernel::StorageEngine;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn run<R>(name: &str, tenant: Option<&str>, db: &std::path::Path, f: impl FnOnce() -> R) -> R {
        with_test_sources(
            vec![sqlite_source(name, tenant)],
            vec![(name.to_string(), conn(db))],
            f,
        )
    }

    fn head(k: &Kernel) -> u64 {
        k.journal_head().unwrap().0
    }

    #[test]
    fn discover_records_a_snapshot_then_reports_no_change_then_the_diff() {
        let k = kernel();
        let db = crm_db("disc");
        run("crm", None, &db, || {
            let first = tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            assert_eq!(first["changed"], true);
            assert_eq!(first["containers"], 2);
            assert_eq!(first["references"], 1);
            assert_eq!(
                first["diff"]["added_containers"],
                json!(["customers", "orders"])
            );
            let before = head(&k);
            let again = tool_sources_discover(&k, &json!({"source": "crm", "mode": "sample"}), "x")
                .unwrap();
            assert_eq!(again["changed"], false);
            assert_eq!(head(&k), before);
            make(&db, "ALTER TABLE customers ADD COLUMN phone TEXT;");
            let third = tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            assert_eq!(third["changed"], true);
            assert_eq!(
                third["diff"]["changed"][0]["added_fields"],
                json!(["phone"])
            );
            assert_eq!(third["previous_fingerprint"], first["fingerprint"]);
        });
    }

    #[test]
    fn profile_mode_keeps_profiles_apart_from_the_schema() {
        let k = kernel();
        let db = crm_db("prof");
        run("crm", None, &db, || {
            let src = find_source(&k, "crm", None).unwrap();
            let first =
                tool_sources_discover(&k, &json!({"source": "crm", "mode": "profile"}), "x")
                    .unwrap();
            assert_eq!(
                first["changed"], true,
                "the first run records the schema too"
            );
            assert_eq!(first["profiled"], 2);
            assert_eq!(first["profiles_written"], 2);
            assert_eq!(first["unmatched_exclude"], json!([]));
            let stored = store::latest_profiles(&k, &src).unwrap();
            assert_eq!(stored["customers"].profile.rows_read, 1);
            assert_eq!(stored["orders"].profile.rows_read, 0);
            // the profile never moves the fingerprint: a schema run after it is no change
            let schema = tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            assert_eq!(
                (schema["changed"].clone(), schema["fingerprint"].clone()),
                (json!(false), first["fingerprint"].clone())
            );
            let before = head(&k);
            let again =
                tool_sources_discover(&k, &json!({"source": "crm", "mode": "profile"}), "x")
                    .unwrap();
            assert_eq!(
                (again["changed"].clone(), again["profiles_written"].clone()),
                (json!(false), json!(0))
            );
            assert_eq!(head(&k), before, "an unchanged profile writes nothing");
            make(&db, "INSERT INTO orders VALUES (1, 1, 9.5);");
            let grown =
                tool_sources_discover(&k, &json!({"source": "crm", "mode": "profile"}), "x")
                    .unwrap();
            assert_eq!(
                (grown["changed"].clone(), grown["profiles_written"].clone()),
                (json!(false), json!(1)),
                "new rows refresh the profile, not the schema"
            );
            assert_eq!(
                store::latest_profiles(&k, &src).unwrap()["orders"]
                    .profile
                    .rows_read,
                1
            );
            // a container that leaves the source takes its profile with it, whichever mode notices
            make(&db, "DROP TABLE orders;");
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            let left = store::latest_profiles(&k, &src).unwrap();
            assert_eq!(left.keys().collect::<Vec<_>>(), ["customers"]);
        });
    }

    #[test]
    fn a_profile_of_another_schema_or_under_other_settings_is_never_served_as_current() {
        let k = kernel();
        let db = crm_db("stale");
        let served = |k: &Kernel| -> Vec<String> {
            let r = tool_sources_profiles(k, &json!({"source": "crm"}), "x").unwrap();
            r["profiles"].as_object().unwrap().keys().cloned().collect()
        };
        let profile = |k: &Kernel| {
            tool_sources_discover(k, &json!({"source": "crm", "mode": "profile"}), "x").unwrap()
        };
        run("crm", None, &db, || {
            profile(&k);
            assert_eq!(served(&k), ["customers", "orders"]);
            // a schema run sees customers change: its profile describes the old table, orders' still holds
            make(&db, "ALTER TABLE customers ADD COLUMN tier TEXT;");
            tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            assert_eq!(served(&k), ["orders"]);
            profile(&k);
            assert_eq!(served(&k), ["customers", "orders"]);
        });
        // the operator excludes a column: what was read under the old settings is not served
        let mut s = sqlite_source("crm", None);
        s.exclude = BTreeMap::from([("customers".into(), vec!["email".into()])]);
        with_test_sources(vec![s], vec![("crm".into(), conn(&db))], || {
            assert!(served(&k).is_empty(), "{:?}", served(&k));
            profile(&k);
            assert_eq!(served(&k), ["customers", "orders"]);
        });
    }

    #[test]
    fn no_raw_value_is_persisted() {
        let engine = Arc::new(aikoql_kernel::MemoryEngine::new());
        let k = Arc::new(
            Kernel::open(
                engine.clone(),
                Arc::new(aikoql_kernel::ManualClock::new(10_000)),
                0xBEEF,
            )
            .unwrap(),
        );
        let db = tmp_db("raw");
        make(
            &db,
            "CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT, secret TEXT, tier TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
             INSERT INTO people SELECT i, 'canaryMail' || i || '@q.test', 'canarySecret' || i,
                 'canaryTier' || (i % 2) FROM n;",
        );
        let mut src = sqlite_source("crm", None);
        src.exclude = BTreeMap::from([("people".into(), vec!["secret".into()])]);
        src.reveal = BTreeMap::from([("people".into(), vec!["tier".into(), "secret".into()])]);
        with_test_sources(vec![src], vec![("crm".into(), conn(&db))], || {
            let reply =
                tool_sources_discover(&k, &json!({"source": "crm", "mode": "profile"}), "x")
                    .unwrap();
            assert_eq!(reply["profiles_written"], 1);
            // every byte the store holds, keys and values, as the engine has them
            let stored: Vec<u8> = engine
                .scan(b"")
                .unwrap()
                .into_iter()
                .flat_map(|(key, value)| key.into_iter().chain(value))
                .collect();
            let held = |text: &[u8], needle: &str| {
                text.windows(needle.len()).any(|w| w == needle.as_bytes())
            };
            // a revealed column's values are stored as written: the scan can see a value when one is there
            assert!(held(&stored, "canaryTier1"), "revealed values are kept");
            let sent = reply.to_string();
            for hidden in ["canaryMail", "canarySecret"] {
                assert!(!held(&stored, hidden), "{hidden} was stored");
                assert!(!sent.contains(hidden), "{hidden} was returned");
            }
        });
    }

    #[test]
    fn indexes_that_could_not_be_read_come_back_as_a_warning() {
        use aikoql_ingestion::{ConnectorMetadata, ContainerInfo};
        let c = |name: &str, unknown: Option<&str>| ContainerInfo {
            name: name.into(),
            indexes_unknown: unknown.map(String::from),
            ..Default::default()
        };
        let meta = ConnectorMetadata {
            containers: vec![
                c("a", Some("not permitted")),
                c("b", None),
                c("c", Some("not permitted")),
            ],
            ..Default::default()
        };
        let w = warnings(crate::sources::SourceKind::Clickhouse, &meta);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].contains("indexes of 2 containers are unknown (not permitted)")
                && w[0].contains("a, c")
                && w[0].contains("SELECT ON system.data_skipping_indices"),
            "{}",
            w[0]
        );
        let known = ConnectorMetadata {
            containers: vec![c("b", None)],
            ..Default::default()
        };
        assert!(warnings(crate::sources::SourceKind::Clickhouse, &known).is_empty());
        let wide = ConnectorMetadata {
            containers: vec![ContainerInfo {
                name: "events".into(),
                fields_truncated: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let w = warnings(crate::sources::SourceKind::Mongodb, &wide);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].contains("fields of 1 container were cut") && w[0].contains("events"),
            "{}",
            w[0]
        );
        // the reply always carries the list, empty when nothing is unknown
        let db = crm_db("warn");
        let k = kernel();
        run("crm", None, &db, || {
            let r = tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap();
            assert_eq!(r["warnings"], json!([]));
        });
    }

    fn many_db(tag: &str) -> std::path::PathBuf {
        let p = tmp_db(tag);
        make(
            &p,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
             INSERT INTO t SELECT i, 'n' || i FROM n;",
        );
        p
    }

    #[test]
    fn a_profile_budget_only_lowers_the_source_limits() {
        let k = kernel();
        let db = many_db("budget");
        run("crm", None, &db, || {
            let call = |extra: J| {
                let mut a = json!({"source": "crm", "mode": "profile"});
                a.as_object_mut()
                    .unwrap()
                    .extend(extra.as_object().unwrap().clone());
                tool_sources_discover(&k, &a, "x")
            };
            let whole = call(json!({})).unwrap();
            assert_eq!(whole["rows_read"], 50);
            let tight = call(json!({"budget": {"rows": 5, "bytes": 4096, "ms": 1000}})).unwrap();
            assert_eq!(tight["rows_read"], 5);
            // the budget bounds the profile, never the schema sample: same schema, same fingerprint
            assert_eq!(tight["fingerprint"], whole["fingerprint"]);
            assert_eq!(tight["changed"], false);
            let p = tool_sources_profiles(&k, &json!({"source": "crm"}), "x").unwrap();
            assert_eq!(
                p["profiles"]["t"]["profile"]["budget"],
                json!({"rows": 5, "bytes": 4096, "ms": 1000})
            );
            // a budget is checked against the source's own limits (100 rows, 1 MiB, 3 s × 0.75)
            for bad in [
                json!({"budget": {"rows": 101}}),
                json!({"budget": {"rows": 0}}),
                json!({"budget": {"bytes": (1u64 << 20) + 1}}),
                json!({"budget": {"ms": 2_251}}),
                json!({"budget": {"rows": "5"}}),
                json!({"budget": {"rows": -1}}),
                json!({"budget": {"reveal": {"t": ["name"]}}}),
                json!({"budget": 5}),
            ] {
                let e = call(bad.clone()).unwrap_err();
                assert!(e.starts_with(INVALID) && e.contains("budget"), "{bad}: {e}");
            }
            let e =
                tool_sources_discover(&k, &json!({"source": "crm", "budget": {"rows": 5}}), "x")
                    .unwrap_err();
            assert!(e.starts_with(INVALID) && e.contains("profile"), "{e}");
            // the ceilings themselves are allowed
            call(json!({"budget": {"rows": 100, "bytes": 1u64 << 20, "ms": 2_250}})).unwrap();
        });
    }

    #[test]
    fn the_profile_route_reads_what_the_last_profile_stored() {
        let k = kernel();
        let db = crm_db("profiles-route");
        run("crm", Some("acme"), &db, || {
            let read = |a: J| tool_sources_profiles(&k, &a, "x");
            let none = read(json!({"source": "crm", "tenant": "acme"})).unwrap();
            assert_eq!(none, json!({"source": "crm", "profiles": {}}));
            tool_sources_discover(
                &k,
                &json!({"source": "crm", "mode": "profile", "tenant": "acme"}),
                "x",
            )
            .unwrap();
            let r = read(json!({"source": "crm", "tenant": "acme"})).unwrap();
            let customers = &r["profiles"]["customers"];
            assert_eq!(customers["profile"]["method"], "key_order");
            assert_eq!(customers["profile"]["rows_read"], 1);
            assert!(customers["fields"]["email"].is_object(), "{r}");
            // another tenant, or none, cannot find it; arguments are checked
            for a in [
                json!({"source": "crm", "tenant": "globex"}),
                json!({"source": "crm"}),
            ] {
                assert!(read(a).unwrap_err().contains("source not found"));
            }
            assert!(read(json!({})).unwrap_err().starts_with(INVALID));
        });
    }

    #[test]
    fn the_sources_list_keeps_the_warnings_of_the_last_run() {
        use aikoql_ingestion::{ConnectorMetadata, ContainerInfo};
        let k = kernel();
        let db = crm_db("list-warn");
        run("crm", None, &db, || {
            let meta = ConnectorMetadata {
                connector_type: "sqlite".into(),
                containers: vec![
                    ContainerInfo {
                        name: "a".into(),
                        indexes_unknown: Some("not permitted".into()),
                        ..Default::default()
                    },
                    ContainerInfo {
                        name: "b".into(),
                        fields_truncated: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            };
            store::record_snapshot(&k, &sqlite_source("crm", None), &meta).unwrap();
            let list = tool_sources_list(&k, &J::Null).unwrap();
            let w = &list[0]["last"]["warnings"];
            assert_eq!(w.as_array().map(Vec::len), Some(2), "{list}");
            assert!(w[0]
                .as_str()
                .unwrap()
                .contains("indexes of 1 container are unknown"));
            assert!(w[1]
                .as_str()
                .unwrap()
                .contains("fields of 1 container were cut"));
        });
    }

    /// MCP discovers and reads profiles too, as `discover_source` and `source_profiles`: admin only, and
    /// in the session's own tenant whatever tenant the call names.
    #[test]
    fn mcp_discovers_and_reads_profiles_as_admin_in_the_sessions_tenant() {
        use crate::session::{inject_for_session, McpSession, TrustMode};
        let db = crm_db("mcp-discover");
        run("crm", Some("acme"), &db, || {
            let k = kernel();
            let txns: crate::tools::TxnRegistry = crate::Mutex::new(crate::HashMap::new());
            let call_as = |tool: &str, tenant: Option<&str>, roles: &[&str], args: J| {
                let mut session = McpSession {
                    agent_id: "probe".into(),
                    tenant: tenant.map(String::from),
                    roles: roles.iter().map(|r| r.to_string()).collect(),
                    trust_mode: TrustMode::Tcp,
                    ..Default::default()
                };
                let args = inject_for_session(&args, &session).unwrap();
                crate::tool_registry::call_tool(&k, tool, &args, "x", &mut session, None, &txns)
            };
            // naming another tenant over the network is refused, never answered in the session's
            let named = json!({"source": "crm", "tenant": "globex"});
            let tcp = McpSession {
                tenant: Some("acme".into()),
                trust_mode: TrustMode::Tcp,
                ..Default::default()
            };
            assert!(inject_for_session(&named, &tcp).is_err());
            // the session's tenant applies
            let discover = json!({"source": "crm", "mode": "profile"});
            let profiles = json!({"source": "crm"});
            for (tool, args) in [
                ("discover_source", &discover),
                ("source_profiles", &profiles),
            ] {
                for roles in [&["developer"][..], &["operator"], &["agent"], &["viewer"]] {
                    let text = format!("{:?}", call_as(tool, Some("acme"), roles, args.clone()));
                    assert!(
                        text.contains("capability denied"),
                        "{tool} {roles:?}: {text}"
                    );
                }
                let untenanted = format!("{:?}", call_as(tool, None, &["admin"], args.clone()));
                assert!(
                    untenanted.contains("source not found"),
                    "{tool}: {untenanted}"
                );
            }
            assert!(
                store::latest_profiles(&k, &sqlite_source("crm", Some("acme")))
                    .unwrap()
                    .is_empty()
            );
            let body = |out: J| -> J {
                assert_eq!(out["isError"], false, "{out}");
                serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap()
            };
            let d = body(
                call_as(
                    "discover_source",
                    Some("acme"),
                    &["admin"],
                    discover.clone(),
                )
                .unwrap(),
            );
            assert_eq!(d["profiled"], 2, "{d}");
            let p = body(
                call_as(
                    "source_profiles",
                    Some("acme"),
                    &["admin"],
                    profiles.clone(),
                )
                .unwrap(),
            );
            assert_eq!(p["profiles"]["customers"]["profile"]["rows_read"], 1, "{p}");
        });
    }

    #[test]
    fn a_link_check_is_counted_and_audited_by_number_only() {
        let k = kernel();
        let db = crm_db("link-metrics");
        let audit_db = tmp_db("link-metrics-audit");
        let audit_db = audit_db.to_str().unwrap();
        let counter = |name: &str| -> u64 {
            crate::observability::prometheus_source_metrics()
                .lines()
                .find_map(|l| l.strip_prefix(name)?.trim().parse().ok())
                .unwrap_or_else(|| panic!("{name} missing"))
        };
        let names = [
            "aikoql_source_links_total{status=\"verified\"}",
            "aikoql_source_links_total{status=\"unverified\"}",
            "aikoql_source_links_total{status=\"rejected\"}",
            "aikoql_source_link_probes_total",
        ];
        let before: Vec<u64> = names.iter().map(|n| counter(n)).collect();
        run("crm", None, &db, || {
            let r =
                tool_sources_discover(&k, &json!({"source": "crm", "mode": "profile"}), audit_db)
                    .unwrap();
            let l = &r["links"];
            let n = |key: &str| l[key].as_u64().unwrap_or_else(|| panic!("{key}: {r}"));
            let log = std::fs::read_to_string(crate::audit::audit_log_path(audit_db)).unwrap();
            let line: J = serde_json::from_str(log.lines().last().unwrap()).unwrap();
            let detail = line["detail"].as_str().unwrap();
            let want = format!(
                "links={}/{}/{}",
                n("verified"),
                n("unverified"),
                n("rejected")
            );
            assert!(detail.contains(&want), "{detail} vs {want}");
            // other tests count too: the scrape grew by at least this run
            let after: Vec<u64> = names.iter().map(|n| counter(n)).collect();
            for (i, key) in ["verified", "unverified", "rejected", "probes"]
                .iter()
                .enumerate()
            {
                assert!(after[i] >= before[i] + n(key), "{key}");
            }
            assert!(n("verified") + n("unverified") + n("rejected") > 0, "{r}");
        });
    }

    #[test]
    fn discovery_reports_rows_bytes_and_duration() {
        let k = kernel();
        let db = crm_db("report");
        let audit_db = tmp_db("report-audit");
        let audit_db = audit_db.to_str().unwrap();
        let counter = |name: &str| -> u64 {
            crate::observability::prometheus_source_metrics()
                .lines()
                .find_map(|l| l.strip_prefix(name)?.trim().parse().ok())
                .unwrap_or_else(|| panic!("{name} missing"))
        };
        let before = (
            counter("aikoql_source_profile_rows_total"),
            counter("aikoql_source_profile_bytes_total"),
            counter("aikoql_source_discoveries_total{mode=\"profile\"}"),
        );
        run("crm", None, &db, || {
            let r =
                tool_sources_discover(&k, &json!({"source": "crm", "mode": "profile"}), audit_db)
                    .unwrap();
            // customers holds one row, orders none
            assert_eq!(r["rows_read"], 1);
            let bytes = r["bytes_read"].as_u64().unwrap();
            assert!(bytes > 0);
            assert!(r["duration_ms"].is_u64(), "{r}");
            let log = std::fs::read_to_string(crate::audit::audit_log_path(audit_db)).unwrap();
            let line: J = serde_json::from_str(log.lines().last().unwrap()).unwrap();
            let detail = line["detail"].as_str().unwrap();
            assert!(
                detail.contains(&format!("rows=1 bytes={bytes} ms=")),
                "{detail}"
            );
            // other tests count too, so the scrape grew by at least this run
            assert!(counter("aikoql_source_profile_rows_total") > before.0);
            assert!(counter("aikoql_source_profile_bytes_total") >= before.1 + bytes);
            assert!(counter("aikoql_source_discoveries_total{mode=\"profile\"}") > before.2);
            let schema = tool_sources_discover(&k, &json!({"source": "crm"}), audit_db).unwrap();
            assert!(schema["duration_ms"].is_u64() && schema.get("rows_read").is_none());
        });
    }

    #[test]
    fn tenant_isolation_of_profiles_terms_embeddings() {
        // embeddings of profiles and terms do not exist yet; profiles and terms are covered here
        // one store; the source "crm" belongs to acme, then is configured for globex over another database
        let k = kernel();
        let (a, b) = (tmp_db("tenant-a"), tmp_db("tenant-b"));
        make(
            &a,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, v TEXT, cust_qty INTEGER); INSERT INTO customers VALUES (1, 'acmeCanary', 2);",
        );
        make(
            &b,
            "CREATE TABLE invoices (id INTEGER PRIMARY KEY, v TEXT, item_qty INTEGER); INSERT INTO invoices VALUES (1, 'globexCanary', 3);",
        );
        let source = |tenant: &str, table: &str| {
            let mut s = sqlite_source("crm", Some(tenant));
            s.reveal = BTreeMap::from([(table.into(), vec!["v".into()])]);
            s
        };
        let (acme, globex) = (source("acme", "customers"), source("globex", "invoices"));
        let profile = |src: &SourceConfig, db: &std::path::Path, tenant: &str| {
            with_test_sources(vec![src.clone()], vec![("crm".into(), conn(db))], || {
                tool_sources_discover(
                    &k,
                    &json!({"source": "crm", "mode": "profile", "tenant": tenant}),
                    "x",
                )
            })
        };
        assert_eq!(profile(&acme, &a, "acme").unwrap()["profiles_written"], 1);
        // globex's first run finds nothing of acme's to reuse, replace or remove
        assert_eq!(
            profile(&globex, &b, "globex").unwrap()["profiles_written"],
            1
        );
        let held = |src: &SourceConfig| {
            let p = store::latest_profiles(&k, src).unwrap();
            (
                p.keys().cloned().collect::<Vec<_>>(),
                serde_json::to_string(&p).unwrap(),
            )
        };
        let (acme_keys, acme_json) = held(&acme);
        let (globex_keys, globex_json) = held(&globex);
        assert_eq!(
            (acme_keys, globex_keys),
            (vec!["customers".to_string()], vec!["invoices".to_string()])
        );
        assert!(acme_json.contains("acmeCanary") && !acme_json.contains("globex"));
        assert!(globex_json.contains("globexCanary") && !globex_json.contains("acme"));
        // the same name with no tenant holds nothing of either
        assert!(store::latest_profiles(&k, &sqlite_source("crm", None))
            .unwrap()
            .is_empty());
        // asking for the other tenant's source is the same answer as a source that does not exist
        assert_eq!(
            profile(&globex, &b, "acme").unwrap_err(),
            crate::sources::NOT_FOUND
        );
        // each tenant's terms are its own: a run records them in the tenant, and no other tenant sees them
        let terms = |src: &SourceConfig, db: &std::path::Path, tenant: &str| {
            with_test_sources(vec![src.clone()], vec![("crm".into(), conn(db))], || {
                let args = json!({"sources": ["crm"], "tenant": tenant, "subject": "admin", "roles": ["admin"]});
                crate::sources::proposals::tool_sources_proposals(&k, &args, "x").unwrap();
            });
            let who = aikoql_kernel::Subject::with_roles("test", &["admin"]).in_tenant(tenant);
            let mut seen: Vec<String> = k
                .scan_by_type(&who, aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE)
                .unwrap()
                .iter()
                .filter_map(|ko| {
                    let p = aikoql_kernel::knowledge::proposal::ProposalDef::from_property_map(
                        &ko.properties,
                    )
                    .unwrap();
                    match (&p.kind, &p.candidate) {
                        (
                            aikoql_kernel::knowledge::proposal::ProposalKind::Term,
                            aikoql_kernel::Value::Map(m),
                        ) => Some(format!("{:?}", m["term"])),
                        _ => None,
                    }
                })
                .collect();
            seen.sort();
            seen
        };
        assert_eq!(terms(&acme, &a, "acme"), ["Text(\"customer quantity\")"]);
        assert_eq!(terms(&globex, &b, "globex"), ["Text(\"item quantity\")"]);
    }

    #[test]
    fn unknown_and_foreign_tenant_sources_look_identical() {
        let k = kernel();
        let db = crm_db("tenant");
        run("crm", Some("acme"), &db, || {
            let foreign =
                tool_sources_discover(&k, &json!({"source": "crm", "tenant": "globex"}), "x")
                    .unwrap_err();
            let none = tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap_err();
            let missing =
                tool_sources_discover(&k, &json!({"source": "nope", "tenant": "acme"}), "x")
                    .unwrap_err();
            assert_eq!(foreign, crate::sources::NOT_FOUND);
            assert_eq!(
                (none.as_str(), missing.as_str()),
                (crate::sources::NOT_FOUND, crate::sources::NOT_FOUND)
            );
            assert!(
                tool_sources_discover(&k, &json!({"source": "crm", "tenant": "acme"}), "x").is_ok()
            );
        });
    }

    #[test]
    fn a_failing_source_is_a_secret_free_source_error_and_records_nothing() {
        let k = kernel();
        let missing = std::env::temp_dir()
            .join(format!("very-secret-dir-{}", std::process::id()))
            .join("x.sqlite");
        run("crm", None, &missing, || {
            let before = head(&k);
            let e = tool_sources_discover(&k, &json!({"source": "crm"}), "x").unwrap_err();
            assert!(e.starts_with("source crm: "), "{e}");
            assert!(!e.contains("very-secret-dir"), "{e}");
            assert_eq!(head(&k), before);
            assert_eq!(crate::sources::status_for(&e), Some(502));
        });
    }

    #[test]
    fn list_shows_only_this_tenants_sources_with_their_last_run() {
        let k = kernel();
        let db = crm_db("list");
        with_test_sources(
            vec![
                sqlite_source("crm", Some("acme")),
                sqlite_source("shared", None),
            ],
            vec![("crm".into(), conn(&db)), ("shared".into(), conn(&db))],
            || {
                let names = |tenant: Option<&str>| -> Vec<String> {
                    let args = match tenant {
                        Some(t) => json!({"tenant": t}),
                        None => json!({}),
                    };
                    tool_sources_list(&k, &args)
                        .unwrap()
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|s| s["name"].as_str().unwrap().to_string())
                        .collect()
                };
                assert_eq!(names(Some("acme")), ["crm"]);
                assert_eq!(names(None), ["shared"]);
                assert!(names(Some("globex")).is_empty());
                let before = tool_sources_list(&k, &json!({"tenant": "acme"})).unwrap();
                assert!(before[0]["last"].is_null());
                tool_sources_discover(&k, &json!({"source": "crm", "tenant": "acme"}), "x")
                    .unwrap();
                let after = tool_sources_list(&k, &json!({"tenant": "acme"})).unwrap();
                assert_eq!(after[0]["last"]["containers"], 2);
                assert_eq!(
                    after[0]["last"]["container_names"],
                    json!(["customers", "orders"])
                );
                assert_eq!(after[0]["kind"], "sqlite");
                assert!(
                    after[0].get("url_env").is_none() && after[0].get("connection").is_none(),
                    "no connection detail is exposed"
                );
            },
        );
    }

    #[test]
    fn invalid_arguments_are_client_errors() {
        let k = kernel();
        let db = crm_db("args");
        run("crm", None, &db, || {
            for bad in [
                json!({}),
                json!({"source": 5}),
                json!({"source": ""}),
                json!({"source": "crm", "mode": "wat"}),
                json!({"source": "crm", "tenant": ""}),
                json!({"source": "crm", "tenant": 7}),
                json!([1, 2]),
                J::Null,
            ] {
                let e = tool_sources_discover(&k, &bad, "x").unwrap_err();
                assert!(e.starts_with(INVALID), "{bad} -> {e}");
                assert_eq!(crate::sources::status_for(&e), Some(400));
            }
        });
    }

    #[test]
    fn the_audit_line_has_ids_and_no_connection_detail() {
        let k = kernel();
        let db = crm_db("audit");
        let log_base =
            std::env::temp_dir().join(format!("aikoql-sources-audit-{}", std::process::id()));
        let log_base = log_base.to_str().unwrap().to_string();
        run("crm", None, &db, || {
            tool_sources_discover(&k, &json!({"source": "crm", "subject": "alice"}), &log_base)
                .unwrap();
            let _ = tool_sources_discover(
                &k,
                &json!({"source": "nope", "subject": "alice"}),
                &log_base,
            );
        });
        let path = crate::audit::audit_log_path(&log_base);
        let log = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(
            log.contains("\"tool\":\"sources\"") && log.contains("discovered"),
            "{log}"
        );
        assert!(log.contains("error"), "failures are audited too: {log}");
        assert!(
            !log.contains(db.to_str().unwrap()) && !log.contains("aikoql-sources-"),
            "{log}"
        );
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

    fn random_json(r: &mut Rng, depth: u32) -> J {
        match r.next() % if depth > 4 { 5 } else { 7 } {
            0 => J::Null,
            1 => json!(r.next().is_multiple_of(2)),
            2 => json!(r.next() as i64),
            3 => json!(
                ["", "crm", "nope", "a\u{0}b", "💥", &"x".repeat(300)][(r.next() % 6) as usize]
            ),
            4 => json!(1.5),
            5 => J::Array(
                (0..r.next() % 4)
                    .map(|_| random_json(r, depth + 1))
                    .collect(),
            ),
            _ => J::Object(
                (0..r.next() % 5)
                    .map(|_| {
                        (
                            ["source", "mode", "tenant", "sources", "merges", "x"]
                                [(r.next() % 6) as usize]
                                .to_string(),
                            random_json(r, depth + 1),
                        )
                    })
                    .collect(),
            ),
        }
    }

    #[test]
    fn argument_fuzz_never_panics_and_never_5xx_for_client_errors() {
        let iters = std::env::var("AIKOQL_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(2_000);
        let k = kernel();
        let db = crm_db("fuzz");
        run("crm", None, &db, || {
            for seed in 1..=iters {
                let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
                let args = random_json(&mut r, 0);
                for res in [
                    tool_sources_discover(&k, &args, "x").map(|_| ()),
                    tool_sources_list(&k, &args).map(|_| ()),
                ] {
                    if let Err(e) = res {
                        let s = crate::sources::status_for(&e);
                        assert!(
                            matches!(s, Some(400) | Some(404) | Some(502)),
                            "seed {seed}: {args} -> {e:?} -> {s:?}"
                        );
                        assert!(
                            !e.contains(db.to_str().unwrap()),
                            "seed {seed}: path leaked: {e}"
                        );
                    }
                }
            }
        });
    }
}
