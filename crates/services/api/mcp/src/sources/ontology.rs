//! `POST /api/v1/sources/ontology`: preview and publish the ontology drafted
//! from recorded source schemas, merged into the tenant's manual ontology.

use super::{
    args_obj, audit, find_source, name_arg, store, tenant_arg, INVALID, NOTHING, NO_SCHEMA, STALE,
};
use crate::helpers::value_to_json;
use crate::{json, Kernel, J};
use aikoql_ingestion::{
    definition_from_sources_all, published_view, suggest_identities, suggest_links,
    suggest_merges_counted, AssertSpec, ClassMerge, ClassStatus, LinkSpec, SourceInput,
};
use std::collections::BTreeMap;

const DISCOVERED: &str = "Discovered from";

/// What publishing would do to the tenant's manual ontology.
struct Merged {
    definition: J,
    adds: Vec<String>,
    refreshed: Vec<String>,
    untouched: Vec<String>,
    mappings: Vec<J>,
    warnings: Vec<String>,
}

/// Was this class written by discovery? The description alone is not proof, since a
/// human can type the same words: it must also name containers ("<source>.<container>")
/// that the ontology's mappings tie to this very class, which only discovery writes.
fn written_by_discovery(class: &J, mappings: &[J]) -> bool {
    let Some(keys) = class["description"]
        .as_str()
        .and_then(|d| d.strip_prefix(DISCOVERED))
        .map(str::trim)
        .filter(|k| !k.is_empty())
    else {
        return false;
    };
    let name = name_of(class);
    keys.split(", ").all(|key| {
        key.split_once('.').is_some_and(|(source, container)| {
            let physical = aikoql_ingestion::physical_type(source, container);
            mappings
                .iter()
                .any(|m| m["physical_type"] == physical.as_str() && m["class"] == name.as_str())
        })
    })
}

fn arr(v: &J, key: &str) -> Vec<J> {
    v.get(key)
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default()
}

fn name_of(v: &J) -> String {
    v.get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string()
}

fn valid_business_identities(
    inputs: &[SourceInput],
    identities: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<String>> {
    if identities.is_empty() {
        return BTreeMap::new();
    }
    let excluded = aikoql_ingestion::excluded_columns(inputs);
    let excluded_names: std::collections::HashSet<_> = excluded
        .iter()
        .map(|item| {
            (
                item.source.as_str(),
                item.container.as_str(),
                item.field.as_str(),
            )
        })
        .collect();
    let mut valid = BTreeMap::new();
    for source in inputs {
        for container in &source.meta.containers {
            let key = format!("{}.{}", source.name, container.name);
            let Some(columns) = identities.get(&key) else {
                continue;
            };
            if columns.iter().all(|column| {
                container.fields.iter().any(|field| field.name == *column)
                    && !excluded_names.contains(&(
                        source.name,
                        container.name.as_str(),
                        column.as_str(),
                    ))
            }) {
                valid.insert(key, columns.clone());
            }
        }
    }
    valid
}

/// Merge the discovered draft into the existing manual ontology: what a human
/// wrote is never changed; discovered classes are added; classes that discovery
/// itself wrote earlier are refreshed (properties unioned); existing mappings win.
/// Existing non-empty `identity`, `links`, and `asserts` are never silently
/// overwritten unless explicitly named in the caller's override sets (P1-2).
fn merge_with_overrides(
    existing: Option<&J>,
    draft: &J,
    override_identities: &std::collections::HashSet<String>,
    override_links: &std::collections::HashSet<(String, String)>,
    override_asserts: &std::collections::HashSet<(String, String)>,
) -> Merged {
    let mut warnings = Vec::new();
    let base = existing.cloned().unwrap_or_else(|| {
        json!({
            "namespace": draft["namespace"], "version": draft["version"],
            "classes": [], "relationships": [], "property_defs": [], "mappings": [],
        })
    });
    let mut def = base.clone();
    let (mut classes, mut rels, mut pdefs, mut maps) = (
        arr(&base, "classes"),
        arr(&base, "relationships"),
        arr(&base, "property_defs"),
        arr(&base, "mappings"),
    );
    let (mut adds, mut refreshed, mut added_maps) = (Vec::new(), Vec::new(), Vec::new());

    for dc in arr(draft, "classes") {
        let name = name_of(&dc);
        match classes.iter().position(|c| name_of(c) == name) {
            None => {
                classes.push(dc);
                adds.push(name);
            }
            Some(i) => {
                let ours = written_by_discovery(&classes[i], &maps);
                if !ours {
                    warnings.push(format!(
                        "class {name} already exists and was not written by discovery; kept as is"
                    ));
                    continue;
                }
                let mut props: Vec<J> = arr(&classes[i], "properties");
                for p in arr(&dc, "properties") {
                    if !props.contains(&p) {
                        props.push(p);
                    }
                }
                let changed = props != arr(&classes[i], "properties")
                    || classes[i]["description"] != dc["description"];
                classes[i]["properties"] = J::Array(props);
                classes[i]["description"] = dc["description"].clone();
                if changed {
                    refreshed.push(name);
                }
            }
        }
    }
    for pd in arr(draft, "property_defs") {
        match pdefs.iter().find(|e| name_of(e) == name_of(&pd)) {
            None => pdefs.push(pd),
            Some(e) if e["type"] != pd["type"] => warnings.push(format!(
                "property {} is {} in the existing ontology but {} in discovery; kept the existing type",
                name_of(&pd), e["type"], pd["type"]
            )),
            Some(_) => {}
        }
    }
    for r in arr(draft, "relationships") {
        // a relationship is its name on its domain: one name may connect other classes elsewhere
        match rels
            .iter()
            .find(|e| name_of(e) == name_of(&r) && e["domain"] == r["domain"])
        {
            None => rels.push(r),
            // the one already published on that domain stays
            Some(e) if e["range"] != r["range"] => warnings.push(format!(
                "ONT-REL-003: relationship {} from {} to {} was not added; {} already has that name to {}",
                name_of(&r), r["domain"], r["range"], e["domain"], e["range"]
            )),
            Some(_) => {}
        }
    }
    for m in arr(draft, "mappings") {
        let key = |x: &J| (x["source"].clone(), x["physical_type"].clone());
        match maps.iter().find(|e| key(e) == key(&m)) {
            None => {
                added_maps.push(m.clone());
                maps.push(m.clone());
            }
            Some(e) if e["class"] != m["class"] => warnings.push(format!(
                "{} {} is already mapped to {}; the discovered mapping to {} was skipped",
                m["source"].as_str().unwrap_or(""),
                m["physical_type"].as_str().unwrap_or(""),
                e["class"],
                m["class"]
            )),
            Some(_) => {}
        }
        // the identity key is not an alias a human may have tuned by hand: a key the
        // owner declares later fills a mapping that has none, and corrects one on a
        // class discovery itself wrote; a key a human wrote on their own class stays
        let want = m["identity"].clone();
        if want.as_array().is_some_and(|a| !a.is_empty()) {
            if let Some(i) = maps.iter().position(|e| {
                e["source"] == m["source"]
                    && e["physical_type"] == m["physical_type"]
                    && e["class"] == m["class"]
            }) {
                if maps[i]["identity"] != want {
                    if maps[i]["allow_duplicates"] == J::Bool(true) {
                        warnings.push(format!(
                            "{} {} has allow_duplicates enabled; skipped attaching identity key",
                            m["source"].as_str().unwrap_or(""),
                            m["physical_type"].as_str().unwrap_or("")
                        ));
                    } else {
                        let had = maps[i]["identity"]
                            .as_array()
                            .is_some_and(|a| !a.is_empty());
                        let pt = m["physical_type"].as_str().unwrap_or("");
                        let explicit = override_identities.contains(pt);
                        let ours = classes
                            .iter()
                            .find(|c| c["name"] == maps[i]["class"])
                            .is_some_and(|c| written_by_discovery(c, &maps));
                        if !had || (ours && explicit) {
                            maps[i]["identity"] = want;
                        } else if had && ours {
                            warnings.push(format!(
                                "{} {} already has an identity key; kept as is (pass explicit identities override to change)",
                                m["source"].as_str().unwrap_or(""),
                                pt
                            ));
                        } else {
                            warnings.push(format!(
                                "{} {} already has an identity key written by hand; kept as is",
                                m["source"].as_str().unwrap_or(""),
                                pt
                            ));
                        }
                    }
                }
            }
        }
        // links (by name) and assertions (by class): one not yet on the mapping is added; the
        // same one pointing elsewhere is corrected on a class discovery wrote and kept (with
        // a warning) on a human's; a draft that says nothing about them never removes any
        for (field, id) in [("links", "name"), ("asserts", "class")] {
            let Some(wanted) = m[field].as_array().filter(|a| !a.is_empty()) else {
                continue;
            };
            let Some(i) = maps.iter().position(|e| {
                e["source"] == m["source"]
                    && e["physical_type"] == m["physical_type"]
                    && e["class"] == m["class"]
            }) else {
                continue;
            };
            let ours = classes
                .iter()
                .find(|c| c["name"] == maps[i]["class"])
                .is_some_and(|c| written_by_discovery(c, &maps));
            let pt = m["physical_type"].as_str().unwrap_or("");
            let mut have = maps[i][field].as_array().cloned().unwrap_or_default();
            let mut changed = false;
            for l in wanted {
                let item_name = l[id].as_str().unwrap_or("");
                let explicit = if field == "links" {
                    override_links.contains(&(pt.to_string(), item_name.to_string()))
                } else {
                    override_asserts.contains(&(pt.to_string(), item_name.to_string()))
                };
                match have.iter().position(|e| e[id] == l[id]) {
                    None => {
                        have.push(l.clone());
                        changed = true;
                    }
                    Some(j) if have[j] == *l => {}
                    Some(j) if ours && explicit => {
                        let mut next = l.clone();
                        if let (Some(old_o), Some(new_o)) =
                            (have[j].as_object(), next.as_object_mut())
                        {
                            for (k, v) in old_o {
                                if !new_o.contains_key(k) {
                                    new_o.insert(k.clone(), v.clone());
                                }
                            }
                        }
                        have[j] = next;
                        changed = true;
                    }
                    Some(_) if ours => warnings.push(format!(
                        "{} {}: {} {} already exists; kept as is (pass explicit override to change)",
                        m["source"].as_str().unwrap_or(""),
                        pt,
                        &field[..field.len() - 1],
                        item_name
                    )),
                    Some(_) => warnings.push(format!(
                        "{} {}: {} {} already points elsewhere and was written by hand; kept as is",
                        m["source"].as_str().unwrap_or(""),
                        pt,
                        &field[..field.len() - 1],
                        item_name
                    )),
                }
            }
            if changed {
                maps[i][field] = J::Array(have);
            }
        }
    }
    let untouched = classes
        .iter()
        .map(name_of)
        .filter(|n| !adds.contains(n) && !refreshed.contains(n))
        .collect();
    def["classes"] = J::Array(classes);
    def["relationships"] = J::Array(rels);
    def["property_defs"] = J::Array(pdefs);
    def["mappings"] = J::Array(maps);
    Merged {
        definition: def,
        adds,
        refreshed,
        untouched,
        mappings: added_maps,
        warnings,
    }
}

const MERGE_SHAPE: &str = "merges must be a list of [\"source.container\", \"source.container\"] pairs or {a, b, properties: [[field of a, field of b], ...]} objects";

/// A merge is a pair of `source.container` references, or an object adding
/// the property alignments the reviewer accepted.
fn parse_merge(p: &J) -> Result<ClassMerge, String> {
    let bad = || format!("{INVALID}{MERGE_SHAPE}");
    let text = |v: &J| v.as_str().filter(|s| s.len() <= 512).map(str::to_string);
    if let Some([J::String(x), J::String(y)]) = p.as_array().map(Vec::as_slice) {
        return Ok(ClassMerge {
            a: x.clone(),
            b: y.clone(),
            properties: Vec::new(),
        });
    }
    let o = p.as_object().ok_or_else(bad)?;
    if o.keys()
        .any(|k| !matches!(k.as_str(), "a" | "b" | "properties"))
    {
        return Err(bad());
    }
    let (a, b) = (
        o.get("a").and_then(text).ok_or_else(bad)?,
        o.get("b").and_then(text).ok_or_else(bad)?,
    );
    let properties = match o.get("properties") {
        None | Some(J::Null) => Vec::new(),
        Some(J::Array(pairs)) if pairs.len() <= 200 => pairs
            .iter()
            .map(|pair| match pair.as_array().map(Vec::as_slice) {
                Some([x, y]) => text(x).zip(text(y)).ok_or_else(bad),
                _ => Err(bad()),
            })
            .collect::<Result<_, _>>()?,
        _ => return Err(bad()),
    };
    Ok(ClassMerge { a, b, properties })
}

pub(crate) fn tool_sources_ontology(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let result = run(k, args);
    let counts = result
        .as_ref()
        .map(super::reserved::audit_counts)
        .unwrap_or_default();
    let detail = |what: &str| {
        format!(
            "{what} {counts} sources={}",
            args.get("sources")
                .map(|s| s.to_string())
                .unwrap_or_default()
        )
    };
    match &result {
        Ok(r) if r["preview"] == true => audit(db_path, args, "previewed", &detail("preview")),
        Ok(r) => audit(
            db_path,
            args,
            "published",
            &format!("{} saved={}", detail("apply"), r["saved"]),
        ),
        Err(e) => audit(
            db_path,
            args,
            "error",
            &format!(
                "{} reason={}",
                detail("ontology"),
                e.chars().take(50).collect::<String>()
            ),
        ),
    }
    result
}

fn run(k: &Kernel, args: &J) -> Result<J, String> {
    let o = args_obj(args)?;
    for key in o.keys() {
        if !matches!(
            key.as_str(),
            "sources"
                | "preview"
                | "merges"
                | "identities"
                | "relationships"
                | "assertions"
                | "fingerprints"
                | "expected_version"
                | "tenant"
                | "subject"
                | "roles"
                | "confine_paths"
                | "run_id"
        ) {
            let safe_key: String = key
                .chars()
                .take(64)
                .map(|c| if c.is_control() { '?' } else { c })
                .collect();
            return Err(format!(
                "{INVALID}unknown argument '{safe_key}' (use preview: false to publish; accepted: sources, preview, merges, identities, relationships, assertions, fingerprints, expected_version, tenant)"
            ));
        }
    }
    let tenant = tenant_arg(o)?;
    let names: Vec<String> = match o.get("sources") {
        Some(J::Array(a)) if !a.is_empty() && a.len() <= 50 => a
            .iter()
            .map(|n| name_arg(Some(n), "sources[]"))
            .collect::<Result<_, _>>()?,
        _ => {
            return Err(format!(
                "{INVALID}sources must be a list of 1-50 source names"
            ))
        }
    };
    let preview = match o.get("preview") {
        None | Some(J::Null) => true,
        Some(J::Bool(b)) => *b,
        _ => return Err(format!("{INVALID}preview must be true or false")),
    };
    let merges: Vec<ClassMerge> = match o.get("merges") {
        None | Some(J::Null) => Vec::new(),
        Some(J::Array(a)) if a.len() <= 1_000 => {
            a.iter().map(parse_merge).collect::<Result<_, _>>()?
        }
        _ => return Err(format!("{INVALID}merges must be a list of merges")),
    };
    // identity keys the owner declares: {"source.container": ["column", ...]}
    let identities: BTreeMap<String, Vec<String>> = match o.get("identities") {
        None | Some(J::Null) => BTreeMap::new(),
        Some(J::Object(m)) if m.len() <= 1_000 => m
            .iter()
            .map(|(k, v)| match v.as_array() {
                Some(cols)
                    if k.len() <= 512
                        && (1..=32).contains(&cols.len())
                        && cols.iter().all(|c| c.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 256)) =>
                {
                    Ok((k.clone(), cols.iter().filter_map(|c| c.as_str().map(str::to_string)).collect()))
                }
                _ => Err(format!(
                    "{INVALID}identities must map \"source.container\" to a list of 1-32 column names"
                )),
            })
            .collect::<Result<_, _>>()?,
        _ => return Err(format!("{INVALID}identities must be an object")),
    };
    // links the owner declares: [{"name", "from": "source.container.column", "to": "..."}]
    let links: Vec<LinkSpec> = match o.get("relationships") {
        None | Some(J::Null) => Vec::new(),
        Some(J::Array(a)) if a.len() <= 200 => a
            .iter()
            .map(|r| {
                let bad = || format!("{INVALID}relationships must be objects {{name, from, to}} of source.container.column references");
                let o = r.as_object().ok_or_else(bad)?;
                if o.keys().any(|k| !matches!(k.as_str(), "name" | "from" | "to")) {
                    return Err(bad());
                }
                let text = |k: &str| o.get(k).and_then(J::as_str).filter(|s| s.len() <= 512).map(str::to_string);
                Ok(LinkSpec { name: text("name").ok_or_else(bad)?, from: text("from").ok_or_else(bad)?, to: text("to").ok_or_else(bad)? })
            })
            .collect::<Result<_, String>>()?,
        _ => return Err(format!("{INVALID}relationships must be a list of at most 200")),
    };
    // assertions: [{"from": "source.container.column", "class", "properties": {physical: canonical}, "rank"?}]
    let asserts: Vec<AssertSpec> = match o.get("assertions") {
        None | Some(J::Null) => Vec::new(),
        Some(J::Array(a)) if a.len() <= 100 => a
            .iter()
            .map(|r| {
                let bad = || {
                    format!(
                        "{INVALID}assertions must be objects {{from, class, properties, rank?}}"
                    )
                };
                let o = r.as_object().ok_or_else(bad)?;
                if o.keys()
                    .any(|k| !matches!(k.as_str(), "from" | "class" | "properties" | "rank"))
                {
                    return Err(bad());
                }
                let text = |k: &str| {
                    o.get(k)
                        .and_then(J::as_str)
                        .filter(|s| s.len() <= 512)
                        .map(str::to_string)
                };
                let properties = match o.get("properties") {
                    Some(J::Object(p)) if p.len() <= 64 => p
                        .iter()
                        .map(|(k, v)| {
                            v.as_str()
                                .filter(|s| s.len() <= 128)
                                .map(|v| (k.clone(), v.to_string()))
                                .ok_or_else(bad)
                        })
                        .collect::<Result<_, _>>()?,
                    _ => return Err(bad()),
                };
                let rank = match o.get("rank") {
                    None => aikoql_kernel::AssertDef::DEFAULT_RANK,
                    Some(v) => v
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(bad)?,
                };
                Ok(AssertSpec {
                    from: text("from").ok_or_else(bad)?,
                    class: text("class").ok_or_else(bad)?,
                    properties,
                    rank,
                })
            })
            .collect::<Result<_, String>>()?,
        _ => return Err(format!("{INVALID}assertions must be a list of at most 100")),
    };
    let given: BTreeMap<String, String> = match o.get("fingerprints") {
        None | Some(J::Null) => BTreeMap::new(),
        Some(J::Object(m)) => m
            .iter()
            .map(|(k, v)| {
                v.as_str()
                    .map(|s| (k.clone(), s.to_string()))
                    .ok_or_else(|| {
                        format!("{INVALID}fingerprints must map source names to strings")
                    })
            })
            .collect::<Result<_, _>>()?,
        _ => return Err(format!("{INVALID}fingerprints must be an object")),
    };
    let expected_version =
        match o.get("expected_version") {
            None | Some(J::Null) => None,
            Some(v) => Some(v.as_u64().ok_or_else(|| {
                format!("{INVALID}expected_version must be a non-negative integer")
            })?),
        };

    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    let mut snapshots = Vec::new();
    for n in &unique {
        let src = find_source(k, n, tenant.as_deref())?;
        let meta = store::latest_snapshot(k, &src)?
            .ok_or_else(|| format!("source {n} has {NO_SCHEMA} - discover it first"))?;
        snapshots.push((src, meta));
    }
    let inputs: Vec<SourceInput> = snapshots
        .iter()
        .map(|(s, m)| SourceInput {
            name: &s.name,
            kind: s.kind.as_str(),
            meta: m,
            admit: &s.admit_reserved,
        })
        .collect();
    let valid_identities = valid_business_identities(&inputs, &identities);
    let draft = definition_from_sources_all(&inputs, &merges, &identities, &links, &asserts);
    if !draft.publishable() {
        return Err(format!("{NOTHING}: no containers were discovered"));
    }
    let fingerprints: BTreeMap<String, String> = snapshots
        .iter()
        .map(|(s, m)| (s.name.clone(), m.fingerprint()))
        .collect();

    // whatever is active is the base, whatever its provenance: an auto-discovered
    // ontology is shadowed by the manual one this publish creates, so it must be carried over
    let existing = crate::http::active_ontology_for(k, tenant.as_deref());
    let base = existing.as_ref().map_or("none", |(_, src)| *src);
    let existing_json = existing.as_ref().map(|(ko, _)| {
        J::Object(
            ko.properties
                .iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect(),
        )
    });
    let active_version = existing.as_ref().map(|(ko, _)| ko.version);
    let override_identities: std::collections::HashSet<String> = valid_identities
        .keys()
        .filter_map(|k| {
            k.split_once('.')
                .map(|(s, c)| aikoql_ingestion::physical_type(s, c))
        })
        .collect();
    let override_links: std::collections::HashSet<(String, String)> = links
        .iter()
        .filter_map(|l| {
            let (s, rest) = l.from.split_once('.')?;
            let (c, _) = rest.rsplit_once('.')?;
            Some((aikoql_ingestion::physical_type(s, c), l.name.clone()))
        })
        .collect();
    let override_asserts: std::collections::HashSet<(String, String)> = asserts
        .iter()
        .filter_map(|a| {
            let (s, rest) = a.from.split_once('.')?;
            let (c, _) = rest.rsplit_once('.')?;
            Some((aikoql_ingestion::physical_type(s, c), a.class.clone()))
        })
        .collect();
    let merged = merge_with_overrides(
        existing_json.as_ref(),
        &draft.definition,
        &override_identities,
        &override_links,
        &override_asserts,
    );

    let mut warnings = draft.warnings.clone();
    warnings.extend(merged.warnings.clone());
    let classes: Vec<J> = draft
        .classes
        .iter()
        .map(|c| match &c.status {
            ClassStatus::New => json!({"name": c.name, "sources": c.sources, "status": "new"}),
            ClassStatus::PossibleDuplicate { with } => {
                json!({"name": c.name, "sources": c.sources, "status": "possible_duplicate", "with": with})
            }
        })
        .collect();
    // advice only: pairs the reviewer already merged are not offered again
    let (merge_suggestions, merges_cut) = suggest_merges_counted(&inputs);
    warnings.extend(super::merges_cut_warning(merges_cut));
    let suggestions: Vec<J> = merge_suggestions
        .into_iter()
        .filter(|s| {
            !merges
                .iter()
                .any(|m| (m.a == s.a && m.b == s.b) || (m.a == s.b && m.b == s.a))
        })
        .map(|s| {
            json!({
                "a": s.a, "b": s.b, "confidence": s.confidence, "evidence": s.evidence,
                "properties": s.properties.iter().map(|p| json!({
                    "a_field": p.a_field, "b_field": p.b_field,
                    "confidence": p.confidence, "evidence": p.evidence,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    // keys: what each source declares, and the best guess (with evidence) for the rest
    let identity_suggestions: Vec<J> = suggest_identities(&inputs)
        .into_iter()
        .map(|s| {
            json!({"container": s.container, "columns": s.columns, "confidence": s.confidence,
                   "evidence": s.evidence, "declared": s.declared})
        })
        .collect();
    // links: proposed from the keys; one already declared is not offered again
    let chosen = store::choose_links(k, &snapshots, suggest_links(&inputs, &valid_identities))?;
    let link_suggestions: Vec<J> = chosen
        .links
        .iter()
        .filter(|s| !links.iter().any(|l| l.from == s.from && l.name == s.name))
        .map(aikoql_ingestion::link_json)
        .collect();
    // what was measured, never a score to sort or accept a rejected link by
    let rejected_links: Vec<J> = chosen
        .rejected
        .iter()
        .map(|l| {
            let mut j = aikoql_ingestion::link_json(l);
            if let Some(o) = j.as_object_mut() {
                o.remove("score");
                o.remove("confidence");
            }
            j
        })
        .collect();
    let published = published_view(existing_json.as_ref(), &inputs);
    // a key the ontology already holds is marked, a link it already holds is not proposed again
    let identity_suggestions: Vec<J> = identity_suggestions
        .into_iter()
        .map(|mut s| {
            let held =
                published["identities"][s["container"].as_str().unwrap_or("")] == s["columns"];
            s["published"] = json!(held);
            s
        })
        .collect();
    let link_suggestions: Vec<J> = link_suggestions
        .into_iter()
        .filter(|s| {
            !published["links"].as_array().is_some_and(|l| {
                l.iter()
                    .any(|p| p["name"] == s["name"] && p["from"] == s["from"])
            })
        })
        .collect();
    let mut summary = json!({
        "published": published,
        "links": link_suggestions,
        "rejected_links": rejected_links,
        "composite_links": chosen.composite.iter().map(aikoql_ingestion::link_json).collect::<Vec<J>>(),
        "junctions": chosen.junctions,
        "identities": identity_suggestions,
        "classes": classes, "adds": merged.adds, "refreshed": merged.refreshed,
        "untouched": merged.untouched, "mappings": merged.mappings, "warnings": warnings,
        "fingerprints": fingerprints, "active_version": active_version, "base": base,
        "suggestions": suggestions,
    });
    super::reserved::add_report(&mut summary, &inputs);
    if preview {
        let mut out = summary;
        out["preview"] = json!(true);
        let to_prop_map = |j: &J| -> Result<aikoql_kernel::PropertyMap, String> {
            j.as_object()
                .ok_or_else(|| "ontology must be an object".to_string())?
                .iter()
                .map(|(k, v)| Ok((k.clone(), crate::helpers::json_to_value(v)?)))
                .collect()
        };
        if let Some(old_j) = existing_json.as_ref() {
            match (to_prop_map(old_j), to_prop_map(&merged.definition)) {
                (Ok(old_map), Ok(new_map)) => {
                    match (
                        aikoql_kernel::OntologyDef::from_property_map(&old_map),
                        aikoql_kernel::OntologyDef::from_property_map(&new_map),
                    ) {
                        (Ok(old_def), Ok(new_def)) => {
                            out["diff"] = crate::tools::governance::diff_json(&old_def, &new_def);
                        }
                        (Err(e), _) | (_, Err(e)) => {
                            out["diff_error"] = json!(e.to_string());
                        }
                    }
                }
                (Err(e), _) | (_, Err(e)) => {
                    out["diff_error"] = json!(e);
                }
            }
        }
        return Ok(out);
    }

    // apply: the reviewer must have seen exactly this schema
    if fingerprints.iter().any(|(n, fp)| given.get(n) != Some(fp)) {
        if given.is_empty() {
            return Err(format!(
                "{INVALID}fingerprints from the preview are required to publish"
            ));
        }
        return Err(STALE.to_string());
    }
    if let Some(current) = active_version {
        match expected_version {
            None => {
                return Err(format!(
                    "expected_version required: the current version is {current}"
                ))
            }
            Some(v) if v != current => {
                return Err(format!(
                    "expected_version conflict: the current version is {current}"
                ))
            }
            Some(_) => {}
        }
    }
    let mut out = summary;
    out["preview"] = json!(false);
    if existing_json.as_ref() == Some(&merged.definition) {
        out["saved"] = json!(false);
        out["version"] = json!(active_version);
        return Ok(out);
    }
    let mut save = json!({"definition": merged.definition});
    if let Some(t) = &tenant {
        save["tenant"] = json!(t);
    }
    // the pin guards a manual ontology; an auto one has no manual KO to update, so a
    // racing publisher must be refused by the save itself rather than matched by number
    if let (Some(v), "manual") = (expected_version, base) {
        save["expected_version"] = json!(v);
    }
    for key in ["subject", "roles"] {
        if let Some(v) = args.get(key) {
            save[key] = v.clone();
        }
    }
    let saved = crate::tools::save_ontology(k, &save, crate::tools::SaveOp::Publish)?;
    out["saved"] = json!(true);
    out["koid"] = saved["koid"].clone();
    out["version"] = saved["version"].clone();
    Ok(out)
}

#[cfg(test)]
fn merge(existing: Option<&J>, draft: &J) -> Merged {
    let mut override_identities = std::collections::HashSet::new();
    let mut override_links = std::collections::HashSet::new();
    let mut override_asserts = std::collections::HashSet::new();
    for m in arr(draft, "mappings") {
        let pt = m["physical_type"].as_str().unwrap_or("");
        if m["identity"].as_array().is_some_and(|a| !a.is_empty()) {
            override_identities.insert(pt.to_string());
        }
        for l in arr(&m, "links") {
            if let Some(name) = l["name"].as_str() {
                override_links.insert((pt.to_string(), name.to_string()));
            }
        }
        for a in arr(&m, "asserts") {
            if let Some(class) = a["class"].as_str() {
                override_asserts.insert((pt.to_string(), class.to_string()));
            }
        }
    }
    merge_with_overrides(
        existing,
        draft,
        &override_identities,
        &override_links,
        &override_asserts,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;
    use crate::sources::service::tool_sources_discover;
    use crate::sources::testkit::*;
    use crate::sources::{with_test_sources, STALE};

    /// The name rule's named link on the crm + shop fixtures. Bare `id` to `id`
    /// matches are deliberately absent in both schema and sample mode.
    fn golden_links() -> J {
        let link = |name: &str, from: &str, to: &str, why: &str| {
            json!({"name": name, "from": from, "to": to, "confidence": 0.7_f32, "evidence": [why],
            "verification": {"status": "unchecked", "reason": "not_checked"}})
        };
        json!([link(
            "for_customer",
            "crm.orders.customer_id",
            "crm.customers.id",
            "customer_id names the key of Customer (crm.customers.id)"
        ),])
    }

    fn two_sources<R>(crm: &std::path::Path, shop: &std::path::Path, f: impl FnOnce() -> R) -> R {
        // every publish republishes the process-wide ontology slot; the tests in http/api_rest/tests.rs that assert on it take this lock too
        let _serial = crate::http::ontology_serial();
        with_test_sources(
            vec![sqlite_source("crm", None), sqlite_source("shop", None)],
            vec![("crm".into(), conn(crm)), ("shop".into(), conn(shop))],
            f,
        )
    }

    fn discover(k: &Kernel, name: &str) -> J {
        tool_sources_discover(k, &json!({"source": name}), "x").unwrap()
    }

    fn head(k: &Kernel) -> u64 {
        k.journal_head().unwrap().0
    }

    fn manual(k: &Kernel) -> Option<(aikoql_kernel::KnowledgeObject, aikoql_kernel::OntologyDef)> {
        let (ko, source) = crate::http::active_ontology_for(k, None)?;
        assert_eq!(source, "manual");
        let def = aikoql_kernel::OntologyDef::from_ko(&ko).unwrap();
        Some((ko, def))
    }

    fn apply_args(preview: &J, extra: J) -> J {
        let mut a =
            json!({"sources": ["crm"], "preview": false, "fingerprints": preview["fingerprints"]});
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        a
    }

    #[test]
    fn schema_mode_links_match_name_rule_golden() {
        // schema and sample mode keep the name rule's links exactly, field for field
        let (crm, shop) = (crm_db("golden-crm"), shop_db("golden-shop"));
        for mode in ["schema", "sample"] {
            two_sources(&crm, &shop, || {
                let k = kernel();
                for s in ["crm", "shop"] {
                    tool_sources_discover(&k, &json!({"source": s, "mode": mode}), "x").unwrap();
                }
                let preview = tool_sources_ontology(
                    &k,
                    &json!({"sources": ["crm", "shop"], "preview": true}),
                    "x",
                )
                .unwrap();
                assert_eq!(preview["links"], golden_links(), "{mode}");
            });
        }
    }

    #[test]
    fn duplicate_or_reordered_sources_do_not_hide_a_named_link() {
        let (crm, shop) = (crm_db("duplicate-crm"), shop_db("duplicate-shop"));
        two_sources(&crm, &shop, || {
            let k = kernel();
            discover(&k, "crm");
            discover(&k, "shop");
            let preview = |sources: J| {
                tool_sources_ontology(&k, &json!({"sources": sources, "preview": true}), "x")
                    .unwrap()
            };
            let ordinary = preview(json!(["crm", "shop"]));
            assert_eq!(ordinary["links"], golden_links());
            assert_eq!(
                preview(json!(["crm", "shop", "crm"]))["links"],
                ordinary["links"]
            );
            assert_eq!(preview(json!(["shop", "crm"]))["links"], ordinary["links"]);
        });
    }

    #[test]
    fn invalid_identity_override_cannot_become_a_link_target() {
        let (crm, shop) = (crm_db("bad-key-crm"), shop_db("bad-key-shop"));
        two_sources(&crm, &shop, || {
            let k = kernel();
            discover(&k, "crm");
            let preview = tool_sources_ontology(
                &k,
                &json!({"sources": ["crm"], "preview": true,
                    "identities": {"crm.customers": ["missing_column"]}}),
                "x",
            )
            .unwrap();
            assert!(preview["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning.as_str().unwrap_or("").contains("identity ignored")));
            assert_eq!(
                preview["links"],
                json!([{
                    "name": "for_customer", "from": "crm.orders.customer_id",
                    "to": "crm.customers.id", "confidence": 0.7_f32,
                    "evidence": ["customer_id names the key of Customer (crm.customers.id)"],
                    "verification": {"status": "unchecked", "reason": "not_checked"}
                }])
            );
        });
    }

    #[test]
    fn excluded_loader_column_cannot_override_a_business_identity() {
        let crm = tmp_db("reserved-key-crm");
        make(
            &crm,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, _loader_id INTEGER);
            CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER);",
        );
        let shop = shop_db("reserved-key-shop");
        two_sources(&crm, &shop, || {
            let k = kernel();
            discover(&k, "crm");
            let preview = tool_sources_ontology(
                &k,
                &json!({"sources": ["crm"], "preview": true,
                    "identities": {"crm.customers": ["_loader_id"]}}),
                "x",
            )
            .unwrap();
            assert!(preview["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning.as_str().unwrap_or("").contains("identity ignored")));
            assert_eq!(preview["links"][0]["to"], "crm.customers.id");
            assert!(preview["links"]
                .as_array()
                .unwrap()
                .iter()
                .all(|link| link["to"] != "crm.customers._loader_id"));
        });
    }

    #[test]
    fn a_merge_is_a_pair_or_an_object_with_alignments_and_nothing_else() {
        let ok = parse_merge(&json!(["a.x", "b.y"])).unwrap();
        assert_eq!(
            (ok.a.as_str(), ok.b.as_str(), ok.properties.len()),
            ("a.x", "b.y", 0)
        );
        let m = parse_merge(
            &json!({"a": "a.x", "b": "b.y", "properties": [["email", "email_address"]]}),
        )
        .unwrap();
        assert_eq!(
            m.properties,
            [("email".to_string(), "email_address".to_string())]
        );
        assert!(parse_merge(&json!({"a": "a.x", "b": "b.y"}))
            .unwrap()
            .properties
            .is_empty());
        for bad in [
            json!(["only-one"]),
            json!(["a", "b", "c"]),
            json!([1, 2]),
            json!("a.x"),
            json!(null),
            json!({"a": "a.x"}),
            json!({"a": "a.x", "b": 7}),
            json!({"a": "a.x", "b": "b.y", "extra": 1}),
            json!({"a": "a.x", "b": "b.y", "properties": "email"}),
            json!({"a": "a.x", "b": "b.y", "properties": [["only"]]}),
            json!({"a": "a.x", "b": "b.y", "properties": [["x", 1]]}),
            json!({"a": "a.x", "b": "b.y", "properties": [["x", "y", "z"]]}),
            json!({"a": "x".repeat(513), "b": "b.y"}),
            json!({"a": "a.x", "b": "b.y", "properties": (0..201).map(|_| json!(["x", "y"])).collect::<Vec<_>>()}),
        ] {
            let e = parse_merge(&bad).unwrap_err();
            assert!(e.starts_with(INVALID), "{bad}: {e}");
        }
    }

    #[test]
    fn preview_offers_suggestions_and_stops_offering_an_applied_one() {
        let (k, crm, shop) = (kernel(), crm_db("sg"), shop_db("sg"));
        two_sources(&crm, &shop, || {
            discover(&k, "crm");
            discover(&k, "shop");
            let p = tool_sources_ontology(
                &k,
                &json!({"sources": ["crm", "shop"], "preview": true}),
                "x",
            )
            .unwrap();
            let all = p["suggestions"].as_array().unwrap();
            assert!(
                all.iter()
                    .all(|s| s["a"].as_str().unwrap().split('.').next()
                        != s["b"].as_str().unwrap().split('.').next()),
                "never a same-source pair: {all:?}"
            );
            let applied = tool_sources_ontology(
                &k,
                &json!({"sources": ["crm", "shop"], "preview": true, "merges": [["crm.customers", "shop.clients"]]}),
                "x",
            )
            .unwrap();
            assert!(applied["suggestions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| { !(s["a"] == "crm.customers" && s["b"] == "shop.clients") }));
        });
    }

    // ---- an identity key declared AFTER the first publish (found on the case study) ----

    fn onto(class_desc: &str, identity: Option<Vec<&str>>) -> J {
        let mut m =
            json!({"source": "s", "physical_type": "s:t", "class": "T", "property_map": {}});
        if let Some(cols) = identity {
            m["identity"] = json!(cols);
        }
        json!({"namespace": "sources", "version": "1.0", "relationships": [], "property_defs": [],
               "classes": [{"name": "T", "description": class_desc, "properties": []}],
               "mappings": [m]})
    }

    fn draft_with(identity: Option<Vec<&str>>) -> J {
        let mut d = onto("Discovered from s.t", identity);
        d["mappings"][0]["property_map"] = json!({});
        d
    }

    fn identity_of(m: &Merged) -> J {
        m.definition["mappings"][0]["identity"].clone()
    }

    // ---- links published after the first publish ----

    fn lk(name: &str, col: &str) -> J {
        json!({"name": name, "column": col, "target_source": "postgres", "target_type": "accounts", "target_column": "id"})
    }

    fn with_links(mut o: J, links: Vec<J>) -> J {
        o["mappings"][0]["links"] = J::Array(links);
        o
    }

    fn links_of(m: &Merged) -> Vec<J> {
        m.definition["mappings"][0]["links"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn links_declared_later_are_added_and_a_humans_are_kept() {
        // added to a mapping that had none, and alongside existing ones
        let plain = onto("Discovered from s.t", None);
        let m = merge(
            Some(&plain),
            &with_links(draft_with(None), vec![lk("for_account", "account_id")]),
        );
        assert_eq!(links_of(&m), vec![lk("for_account", "account_id")]);
        let have = with_links(
            onto("Discovered from s.t", None),
            vec![lk("for_account", "account_id")],
        );
        let m = merge(
            Some(&have),
            &with_links(draft_with(None), vec![lk("for_owner", "owner_id")]),
        );
        assert_eq!(
            links_of(&m).len(),
            2,
            "a new link name is added, the old one stays"
        );
        // a draft that says nothing about links never removes any
        assert_eq!(
            links_of(&merge(Some(&have), &draft_with(None))),
            vec![lk("for_account", "account_id")]
        );
        // the same link again is not a change
        let same = merge(
            Some(&have),
            &with_links(draft_with(None), vec![lk("for_account", "account_id")]),
        );
        assert_eq!(same.definition, have);
        // the same name pointing elsewhere: corrected on discovery's class, kept (with a warning) on a human's
        let ours = merge(
            Some(&have),
            &with_links(draft_with(None), vec![lk("for_account", "acct")]),
        );
        assert_eq!(links_of(&ours), vec![lk("for_account", "acct")]);
        let theirs_base = with_links(
            onto("our own T", None),
            vec![lk("for_account", "account_id")],
        );
        let theirs = merge(
            Some(&theirs_base),
            &with_links(draft_with(None), vec![lk("for_account", "acct")]),
        );
        assert_eq!(links_of(&theirs), vec![lk("for_account", "account_id")]);
        assert!(
            theirs
                .warnings
                .iter()
                .any(|w| w.contains("link") && w.contains("kept")),
            "{:?}",
            theirs.warnings
        );
    }

    fn asrt(class: &str, col: &str, rank: u64) -> J {
        json!({"class": class, "key_column": col, "properties": {"status": "status"}, "rank": rank})
    }

    fn asserts_of(m: &Merged) -> Vec<J> {
        m.definition["mappings"][0]["asserts"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn assertions_declared_later_are_added_and_a_humans_are_kept() {
        let with = |mut o: J, a: Vec<J>| {
            o["mappings"][0]["asserts"] = J::Array(a);
            o
        };
        let m = merge(
            Some(&onto("Discovered from s.t", None)),
            &with(draft_with(None), vec![asrt("Account", "id", 10)]),
        );
        assert_eq!(asserts_of(&m), vec![asrt("Account", "id", 10)]);
        let have = with(
            onto("Discovered from s.t", None),
            vec![asrt("Account", "id", 10)],
        );
        // another class is added alongside
        let m = merge(
            Some(&have),
            &with(draft_with(None), vec![asrt("Person", "id", 10)]),
        );
        assert_eq!(asserts_of(&m).len(), 2);
        // silence removes nothing; the same assertion again is no change
        assert_eq!(
            asserts_of(&merge(Some(&have), &draft_with(None))),
            vec![asrt("Account", "id", 10)]
        );
        assert_eq!(
            merge(
                Some(&have),
                &with(draft_with(None), vec![asrt("Account", "id", 10)])
            )
            .definition,
            have
        );
        // a new rank: corrected on discovery's class, kept (with a warning) on a human's
        let ours = merge(
            Some(&have),
            &with(draft_with(None), vec![asrt("Account", "id", 5)]),
        );
        assert_eq!(asserts_of(&ours), vec![asrt("Account", "id", 5)]);
        let human = with(onto("our own T", None), vec![asrt("Account", "id", 10)]);
        let theirs = merge(
            Some(&human),
            &with(draft_with(None), vec![asrt("Account", "id", 5)]),
        );
        assert_eq!(asserts_of(&theirs), vec![asrt("Account", "id", 10)]);
        assert!(
            theirs
                .warnings
                .iter()
                .any(|w| w.contains("assert") && w.contains("kept")),
            "{:?}",
            theirs.warnings
        );
    }

    #[test]
    fn a_key_declared_later_fills_a_mapping_that_had_none() {
        let existing = onto("Discovered from s.t", None);
        let m = merge(Some(&existing), &draft_with(Some(vec!["visitor_id"])));
        assert_eq!(identity_of(&m), json!(["visitor_id"]), "{}", m.definition);
        assert_ne!(
            m.definition, existing,
            "the publish must register as a change"
        );
    }

    #[test]
    fn a_key_may_be_corrected_on_a_class_discovery_wrote_but_never_over_a_humans() {
        // discovery's own class: the new declaration replaces the old
        let ours = onto("Discovered from s.t", Some(vec!["a"]));
        assert_eq!(
            identity_of(&merge(Some(&ours), &draft_with(Some(vec!["b"])))),
            json!(["b"])
        );
        // a hand-written class keeps its key, and says so
        let theirs = onto("our own T", Some(vec!["a"]));
        let m = merge(Some(&theirs), &draft_with(Some(vec!["b"])));
        assert_eq!(identity_of(&m), json!(["a"]));
        assert!(
            m.warnings
                .iter()
                .any(|w| w.contains("identity") && w.contains("kept")),
            "{:?}",
            m.warnings
        );
        // a draft with no key never erases one
        let kept = merge(Some(&ours), &draft_with(None));
        assert_eq!(identity_of(&kept), json!(["a"]));
        // and an unchanged key is not a change
        let same = merge(Some(&ours), &draft_with(Some(vec!["a"])));
        assert_eq!(same.definition, ours);
    }

    #[test]
    fn preview_writes_nothing_and_describes_the_draft() {
        let (k, crm, shop) = (kernel(), crm_db("p1"), shop_db("p1"));
        two_sources(&crm, &shop, || {
            discover(&k, "crm");
            discover(&k, "shop");
            let before = head(&k);
            let p = tool_sources_ontology(
                &k,
                &json!({"sources": ["crm", "shop"], "preview": true}),
                "x",
            )
            .unwrap();
            assert_eq!(head(&k), before, "a preview writes nothing");
            let classes: Vec<&str> = p["classes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["name"].as_str().unwrap())
                .collect();
            assert_eq!(classes, ["Customer", "Order", "Client"]);
            assert_eq!(p["classes"][0]["status"], "new");
            assert_eq!(p["adds"], json!(["Customer", "Order", "Client"]));
            assert_eq!(p["fingerprints"].as_object().unwrap().len(), 2);
            assert!(p["mappings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["physical_type"] == "crm:customers" && m["class"] == "Customer"));
            assert!(p["active_version"].is_null());
        });
    }

    #[test]
    fn publishing_requires_the_fingerprint_the_reviewer_saw() {
        let (k, crm, shop) = (kernel(), crm_db("p2"), shop_db("p2"));
        two_sources(&crm, &shop, || {
            discover(&k, "crm");
            let p = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .unwrap();
            make(&crm, "ALTER TABLE customers ADD COLUMN phone TEXT;");
            discover(&k, "crm"); // the schema moved after the preview
            let e = tool_sources_ontology(&k, &apply_args(&p, json!({})), "x").unwrap_err();
            assert_eq!(e, STALE);
            assert!(manual(&k).is_none(), "nothing was published");
            let e = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": false}), "x")
                .unwrap_err();
            assert!(
                e.starts_with(crate::sources::INVALID),
                "apply without fingerprints: {e}"
            );
        });
    }

    #[test]
    fn publishing_creates_the_ontology_and_the_class_maps_to_the_physical_tables() {
        let (k, crm, shop) = (kernel(), crm_db("p3"), shop_db("p3"));
        two_sources(&crm, &shop, || {
            discover(&k, "crm");
            let p = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .unwrap();
            let r = tool_sources_ontology(&k, &apply_args(&p, json!({})), "x").unwrap();
            assert_eq!(r["saved"], true);
            let (_, def) = manual(&k).expect("a manual ontology exists");
            assert!(def.classes.contains_key("Customer") && def.classes.contains_key("Order"));
            assert!(def.mappings.iter().any(|m| m.class == "Customer"
                && m.physical_type == "crm:customers"
                && m.source == "crm"));
            assert!(def
                .relationships
                .values()
                .any(|r| r.domain.as_deref() == Some("Order")
                    && r.range.as_deref() == Some("Customer")));
        });
    }

    /// Two sources with a container of one name: the import writes only one of them into that
    /// type, so the ontology must not map it to one class two ways. Publishing both either maps
    /// them alike or is refused with a client error naming ONT-MAP-004, never a server error.
    #[test]
    fn two_sources_with_one_container_name_never_map_it_two_ways() {
        let (k, crm, shop) = (kernel(), crm_db("p3dup"), tmp_db("p3dup-shop"));
        make(
            &shop,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, mail TEXT NOT NULL);
             INSERT INTO customers VALUES (7, 'b@y.test');",
        );
        two_sources(&crm, &shop, || {
            discover(&k, "crm");
            discover(&k, "shop");
            let p = tool_sources_ontology(
                &k,
                &json!({"sources": ["crm", "shop"], "preview": true}),
                "x",
            )
            .unwrap();
            let mut args = apply_args(&p, json!({}));
            args["sources"] = json!(["crm", "shop"]);
            match tool_sources_ontology(&k, &args, "x") {
                Ok(r) => {
                    assert_eq!(r["saved"], true, "{r}");
                    let (_, def) = manual(&k).unwrap();
                    let mut seen = std::collections::BTreeMap::new();
                    for m in &def.mappings {
                        let first = seen
                            .entry((m.class.clone(), m.physical_type.clone()))
                            .or_insert_with(|| m.clone());
                        assert_eq!(first.property_map, m.property_map, "{:?}", def.mappings);
                    }
                }
                Err(e) => {
                    assert!(e.contains("ONT-MAP-004"), "{e}");
                    assert_eq!(crate::sources::status_for(&e), Some(400), "{e}");
                }
            }
        });
    }

    #[test]
    fn publishing_never_touches_what_a_human_wrote() {
        let (k, crm, shop) = (kernel(), crm_db("p4"), shop_db("p4"));
        two_sources(&crm, &shop, || {
            crate::tools::tool_save_ontology(
                &k,
                &json!({"definition": {
                    "namespace": "acme", "version": "2.0",
                    "classes": [{"name": "Widget", "description": "hand written", "properties": ["sku"]},
                                {"name": "Customer", "description": "our own Customer", "properties": ["tier"]}],
                    "relationships": [{"name": "made_of", "domain": "Widget", "range": "Widget"}],
                    "property_defs": [{"name": "sku", "type": "Text", "required": true}, {"name": "tier", "type": "Int"}],
                    "mappings": [],
                }}),
            )
            .unwrap();
            let (ko, before) = manual(&k).unwrap();
            discover(&k, "crm");
            let p = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .unwrap();
            assert_eq!(p["active_version"], ko.version);
            assert!(p["untouched"]
                .as_array()
                .unwrap()
                .contains(&json!("Widget")));
            assert!(
                p["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|w| w.as_str().unwrap().contains("Customer")),
                "{}",
                p["warnings"]
            );
            let e = tool_sources_ontology(&k, &apply_args(&p, json!({})), "x").unwrap_err();
            assert!(
                e.starts_with("expected_version required"),
                "a CAS version is mandatory over an existing ontology: {e}"
            );
            tool_sources_ontology(
                &k,
                &apply_args(&p, json!({"expected_version": ko.version})),
                "x",
            )
            .unwrap();
            let (_, after) = manual(&k).unwrap();
            assert_eq!(after.namespace, "acme");
            assert_eq!(
                after.classes["Widget"], before.classes["Widget"],
                "hand-written class untouched"
            );
            assert_eq!(
                after.classes["Customer"], before.classes["Customer"],
                "a same-named human class wins"
            );
            assert_eq!(after.property_defs["sku"], before.property_defs["sku"]);
            assert!(
                after.classes.contains_key("Order"),
                "discovered classes are added"
            );
            assert!(after.relationships_named("made_of").next().is_some());
        });
    }

    #[test]
    fn a_stale_expected_version_is_a_conflict() {
        let (k, crm, shop) = (kernel(), crm_db("p5"), shop_db("p5"));
        two_sources(&crm, &shop, || {
            crate::tools::tool_save_ontology(&k, &json!({"definition": {"namespace": "n", "version": "1", "classes": [{"name": "Widget"}]}})).unwrap();
            discover(&k, "crm");
            let p = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .unwrap();
            let e =
                tool_sources_ontology(&k, &apply_args(&p, json!({"expected_version": 99})), "x")
                    .unwrap_err();
            assert!(
                e.contains("VERSION_CONFLICT") || e.starts_with("expected_version conflict"),
                "{e}"
            );
        });
    }

    #[test]
    fn applying_twice_is_idempotent_and_reapplying_refreshes_only_discovered_classes() {
        let (k, crm, shop) = (kernel(), crm_db("p6"), shop_db("p6"));
        two_sources(&crm, &shop, || {
            discover(&k, "crm");
            let p = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .unwrap();
            tool_sources_ontology(&k, &apply_args(&p, json!({})), "x").unwrap();
            let (ko, def1) = manual(&k).unwrap();
            let before = head(&k);
            let again = tool_sources_ontology(
                &k,
                &apply_args(&p, json!({"expected_version": ko.version})),
                "x",
            )
            .unwrap();
            assert_eq!(again["saved"], false, "identical content writes nothing");
            assert_eq!(head(&k), before);
            // schema drift: new column, nothing changes until a human re-approves
            make(&crm, "ALTER TABLE customers ADD COLUMN phone TEXT;");
            let d = discover(&k, "crm");
            assert_eq!(d["diff"]["changed"][0]["added_fields"], json!(["phone"]));
            let (ko2, _) = manual(&k).unwrap();
            assert_eq!(
                ko2.version, ko.version,
                "drift alone never rewrites the ontology"
            );
            let p2 = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .unwrap();
            assert!(
                p2["refreshed"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("Customer")),
                "{}",
                p2["refreshed"]
            );
            tool_sources_ontology(
                &k,
                &apply_args(&p2, json!({"expected_version": ko2.version})),
                "x",
            )
            .unwrap();
            let (_, def2) = manual(&k).unwrap();
            assert!(!def1.classes["Customer"]
                .properties
                .contains(&"phone".to_string()));
            assert!(def2.classes["Customer"]
                .properties
                .contains(&"phone".to_string()));
            assert!(def2.property_defs.contains_key("phone"));
        });
    }

    /// A column the published mapping reads leaves the source: discovering it records a change
    /// proposal and leaves the published ontology as it was.
    #[test]
    fn discovering_drift_records_a_change_proposal() {
        let (k, crm, shop) = (kernel(), crm_db("p6d"), shop_db("p6d"));
        two_sources(&crm, &shop, || {
            discover(&k, "crm");
            let p = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .unwrap();
            tool_sources_ontology(&k, &apply_args(&p, json!({})), "x").unwrap();
            let (ko, def) = manual(&k).unwrap();
            assert!(
                def.mappings.iter().any(
                    |m| m.physical_type == "crm:orders" && m.property_map.contains_key("total")
                ),
                "{:?}",
                def.mappings
            );
            let quiet = discover(&k, "crm");
            assert_eq!(quiet["drift"]["proposals"], 0, "{quiet}");
            make(&crm, "ALTER TABLE orders DROP COLUMN total;");
            let d = discover(&k, "crm");
            assert_eq!(d["drift"]["proposals"], 1, "{d}");
            let (after, _) = manual(&k).unwrap();
            assert_eq!(
                after.version, ko.version,
                "drift never rewrites the ontology"
            );
            let again = discover(&k, "crm");
            assert_eq!(again["drift"]["written"], 0, "{again}");
        });
    }

    #[test]
    fn an_explicit_merge_makes_one_class_with_two_mappings() {
        let (k, crm, shop) = (kernel(), crm_db("p7"), shop_db("p7"));
        two_sources(&crm, &shop, || {
            discover(&k, "crm");
            discover(&k, "shop");
            let merges = json!([["crm.customers", "shop.clients"]]);
            let p = tool_sources_ontology(
                &k,
                &json!({"sources": ["crm", "shop"], "preview": true, "merges": merges}),
                "x",
            )
            .unwrap();
            let mut a = apply_args(&p, json!({"sources": ["crm", "shop"], "merges": merges}));
            a["fingerprints"] = p["fingerprints"].clone();
            tool_sources_ontology(&k, &a, "x").unwrap();
            let (_, def) = manual(&k).unwrap();
            assert!(def.classes.contains_key("Customer") && !def.classes.contains_key("Client"));
            let maps: Vec<&str> = def
                .mappings
                .iter()
                .filter(|m| m.class == "Customer")
                .map(|m| m.physical_type.as_str())
                .collect();
            assert_eq!(maps.len(), 2, "{maps:?}");
            assert!(maps.contains(&"crm:customers") && maps.contains(&"shop:clients"));
        });
    }

    #[test]
    fn nothing_to_publish_is_a_clean_client_error() {
        let k = kernel();
        let undiscovered = tmp_db("noneyet");
        make(&undiscovered, "SELECT 1;");
        with_test_sources(
            vec![sqlite_source("crm", None)],
            vec![("crm".into(), conn(&undiscovered))],
            || {
                let e =
                    tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                        .unwrap_err();
                assert!(
                    e.contains(crate::sources::NO_SCHEMA),
                    "not discovered yet: {e}"
                );
                assert_eq!(crate::sources::status_for(&e), Some(400));
            },
        );
        let zero = tmp_db("zero");
        make(&zero, "SELECT 1;"); // a valid database with no tables
        with_test_sources(
            vec![sqlite_source("z", None)],
            vec![("z".into(), conn(&zero))],
            || {
                tool_sources_discover(&k, &json!({"source": "z"}), "x").unwrap();
                let e = tool_sources_ontology(&k, &json!({"sources": ["z"], "preview": true}), "x")
                    .unwrap_err();
                assert!(e.starts_with(crate::sources::NOTHING), "{e}");
                assert_eq!(crate::sources::status_for(&e), Some(400));
            },
        );
    }

    #[test]
    fn bad_arguments_are_client_errors() {
        let (k, crm, shop) = (kernel(), crm_db("p9"), shop_db("p9"));
        two_sources(&crm, &shop, || {
            discover(&k, "crm");
            for bad in [
                json!({}),
                json!({"sources": []}),
                json!({"sources": "crm"}),
                json!({"sources": [1]}),
                json!({"sources": ["crm"], "merges": "x"}),
                json!({"sources": ["crm"], "merges": [["only-one"]]}),
                json!({"sources": ["crm"], "merges": [[1, 2]]}),
                json!({"sources": ["crm"], "preview": "yes"}),
                json!({"sources": ["crm"], "fingerprints": [1]}),
                json!({"sources": (0..60).map(|i| format!("s{i}")).collect::<Vec<_>>()}),
            ] {
                let e = tool_sources_ontology(&k, &bad, "x").unwrap_err();
                assert_eq!(crate::sources::status_for(&e), Some(400), "{bad} -> {e}");
            }
            assert_eq!(
                tool_sources_ontology(&k, &json!({"sources": ["nope"], "preview": true}), "x")
                    .unwrap_err(),
                crate::sources::NOT_FOUND
            );
        });
    }

    #[test]
    fn publish_fuzz_random_merges_always_save_a_valid_ontology() {
        let iters = std::env::var("AIKOQL_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(2_000)
            / 20;
        for seed in 1..=iters.max(10) {
            let (k, crm, shop) = (
                kernel(),
                crm_db(&format!("f{seed}")),
                shop_db(&format!("f{seed}")),
            );
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut rnd = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            };
            two_sources(&crm, &shop, || {
                discover(&k, "crm");
                discover(&k, "shop");
                let refs = ["crm.customers", "crm.orders", "shop.clients", "nope.x"];
                let merges: Vec<J> = (0..rnd() % 3)
                    .map(|_| json!([refs[(rnd() % 4) as usize], refs[(rnd() % 4) as usize]]))
                    .collect();
                let base = json!({"sources": ["crm", "shop"], "merges": merges});
                let mut pv = base.clone();
                pv["preview"] = json!(true);
                let p = tool_sources_ontology(&k, &pv, "x")
                    .unwrap_or_else(|e| panic!("seed {seed}: preview {e}"));
                let mut ap = base.clone();
                ap["preview"] = json!(false);
                ap["fingerprints"] = p["fingerprints"].clone();
                tool_sources_ontology(&k, &ap, "x")
                    .unwrap_or_else(|e| panic!("seed {seed}: apply {e}"));
                let (_, def) = manual(&k).unwrap_or_else(|| panic!("seed {seed}: nothing saved"));
                assert!(!def.classes.is_empty(), "seed {seed}");
                assert!(
                    def.mappings
                        .iter()
                        .all(|m| def.classes.contains_key(&m.class)),
                    "seed {seed}: mapping to a missing class"
                );
            });
        }
    }

    #[test]
    fn concurrent_first_publishes_cannot_both_succeed() {
        // Codex review finding: with no ontology at preview time there is no version to
        // pin, so two admins publishing at once could each create one and the later
        // would silently replace the earlier's classes.
        for round in 0..15 {
            let (k, crm, shop) = (
                kernel(),
                crm_db(&format!("race{round}")),
                shop_db(&format!("race{round}")),
            );
            two_sources(&crm, &shop, || {
                discover(&k, "crm");
                discover(&k, "shop");
                let p =
                    tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                        .unwrap();
                let apply = apply_args(&p, json!({}));
                let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
                let handles: Vec<_> = (0..6)
                    .map(|_| {
                        let (k, apply, barrier) = (k.clone(), apply.clone(), barrier.clone());
                        std::thread::spawn(move || {
                            barrier.wait();
                            tool_sources_ontology(&k, &apply, "x")
                        })
                    })
                    .collect();
                let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
                let ok = results.iter().filter(|r| r.is_ok()).count();
                assert_eq!(
                    ok, 1,
                    "round {round}: exactly one first publish may win: {results:?}"
                );
                for r in results.iter().filter_map(|r| r.as_ref().err()) {
                    assert!(
                        r.starts_with("expected_version required"),
                        "round {round}: losers must be told to re-preview: {r}"
                    );
                }
                let kos = k
                    .scan_by_type(
                        &crate::Subject::with_roles("t", &["admin"]),
                        crate::ONTOLOGY_TYPE,
                    )
                    .unwrap();
                assert_eq!(
                    kos.len(),
                    1,
                    "round {round}: one ontology object, not several"
                );
            });
        }
    }

    #[test]
    fn source_publish_on_discovered_base_is_hybrid() {
        // Codex review finding: only a manual ontology was a merge base, so a published
        // source ontology shadowed an active auto-discovered one and dropped its classes.
        let (k, crm, shop) = (kernel(), crm_db("auto"), shop_db("auto"));
        two_sources(&crm, &shop, || {
            seed_object(&k, "Legacy", "legacy-1");
            crate::tools::tool_discover_ontology(&k, &json!({})).expect("auto-discover");
            let (_, source) =
                crate::http::active_ontology_for(&k, None).expect("an active ontology");
            assert_eq!(
                source, "auto-discovered",
                "setup: the active ontology is the auto one"
            );
            discover(&k, "crm");
            let p = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .unwrap();
            assert!(
                p["untouched"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("Legacy")),
                "the auto class is part of the base: {p}"
            );
            assert_eq!(p["base"], "auto-discovered");
            let pin = json!({"expected_version": p["active_version"]});
            tool_sources_ontology(&k, &apply_args(&p, pin), "x").unwrap();
            let (ko, def) = manual(&k).expect("published as the manual ontology");
            assert!(
                def.classes.contains_key("Legacy"),
                "Legacy survived the publish: {:?}",
                def.classes.keys().collect::<Vec<_>>()
            );
            assert!(def.classes.contains_key("Customer") && def.classes.contains_key("Order"));
            assert_eq!(stored_origin(&ko), (Some("hybrid".into()), None));
            let got = crate::tools::tool_get_ontology(&k, &json!({})).unwrap();
            assert_eq!(
                (got["source"].as_str(), got["origin"].as_str()),
                (Some("manual"), Some("hybrid"))
            );
        });
    }

    /// The origin keys a save stored: `(origin, origin_inferred)`.
    fn stored_origin(ko: &aikoql_kernel::KnowledgeObject) -> (Option<String>, Option<bool>) {
        use aikoql_kernel::Value;
        let origin = match ko.properties.get("origin") {
            Some(Value::Text(s)) => Some(s.clone()),
            _ => None,
        };
        let inferred = match ko.properties.get("origin_inferred") {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        };
        (origin, inferred)
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Base {
        None,
        Manual,
        ManualInferred,
        Hybrid,
        Discovered,
    }
    const BASES: [Base; 5] = [
        Base::None,
        Base::Manual,
        Base::ManualInferred,
        Base::Hybrid,
        Base::Discovered,
    ];

    fn plain_def() -> J {
        json!({"namespace": "n", "version": "1.0", "classes": [{"name": "Legacy"}]})
    }

    /// Stores `base` as the scope's active ontology (plus one object discovery can find).
    fn make_base(k: &Kernel, base: Base) {
        seed_object(k, "Legacy", "legacy-1");
        let remember = |props: J| {
            crate::tools::tool_remember(
                &k.clone_handle().with_ungoverned_ontology_writes(true),
                &json!({"subject": "admin", "roles": ["admin"], "type_name": "Ontology", "properties": props}),
            )
            .expect("seed ontology");
        };
        match base {
            Base::None => {}
            Base::Manual => {
                crate::tools::tool_save_ontology(k, &json!({"definition": plain_def()})).unwrap();
            }
            // what a server without origin stored: no origin keys, no tag
            Base::ManualInferred => remember(plain_def()),
            Base::Hybrid => {
                let mut d = plain_def();
                d["origin"] = json!("hybrid");
                remember(d)
            }
            Base::Discovered => {
                crate::tools::tool_discover_ontology(k, &json!({})).unwrap();
            }
        }
    }

    /// The manual-group ontology (the one a REST save or a publish updates), if any.
    fn manual_group(k: &Kernel) -> Option<aikoql_kernel::KnowledgeObject> {
        crate::http::active_ontology_for(k, None)
            .filter(|(_, s)| *s == "manual")
            .map(|(ko, _)| ko)
    }

    /// A REST save of the active definition, as Studio sends it, with a forged origin.
    fn rest_save(k: &Kernel) {
        let active = crate::http::active_ontology_for(k, None);
        let mut def = match &active {
            Some((ko, _)) => {
                let m: serde_json::Map<String, J> = ko
                    .properties
                    .iter()
                    .map(|(k, v)| (k.clone(), crate::helpers::value_to_json(v)))
                    .collect();
                J::Object(m)
            }
            None => plain_def(),
        };
        def["origin"] = json!("discovered");
        def["origin_inferred"] = json!(false);
        let mut args = json!({"definition": def, "subject": "admin", "roles": ["admin"]});
        if let Some((ko, "manual")) = &active {
            args["expected_version"] = json!(ko.version);
        }
        crate::tools::tool_save_ontology(k, &args).expect("rest save");
    }

    fn publish(k: &Kernel) {
        discover(k, "crm");
        let p =
            tool_sources_ontology(k, &json!({"sources": ["crm"], "preview": true}), "x").unwrap();
        let pin = json!({"expected_version": p["active_version"], "subject": "admin", "roles": ["admin"]});
        tool_sources_ontology(k, &apply_args(&p, pin), "x").expect("publish");
    }

    #[test]
    fn origin_truth_table() {
        // (base, operation) -> the origin keys stored on the manual-group ontology afterwards
        let hybrid = (Some("hybrid".to_string()), None);
        let manual = (Some("manual".to_string()), None);
        for base in BASES {
            for op in ["rest", "publish", "discovery"] {
                let tag = format!("origin-{base:?}-{op}").to_lowercase();
                let (k, crm, shop) = (kernel(), crm_db(&tag), shop_db(&tag));
                two_sources(&crm, &shop, || {
                    make_base(&k, base);
                    let manual_before = manual_group(&k);
                    match op {
                        "rest" => rest_save(&k),
                        "publish" => publish(&k),
                        _ => {
                            crate::tools::tool_discover_ontology(&k, &json!({})).unwrap();
                        }
                    }
                    let cell = format!("{base:?} x {op}");
                    let got = crate::tools::tool_get_ontology(&k, &json!({})).unwrap();
                    if op == "discovery" {
                        // discovery writes only its own object, as discovered, and never the manual one
                        let auto = k
                            .scan_by_type(
                                &crate::Subject::with_roles("a", &["admin"]),
                                crate::ONTOLOGY_TYPE,
                            )
                            .unwrap()
                            .into_iter()
                            .find(|ko| ko.metadata.tags.iter().any(|t| t == "auto-discovered"))
                            .expect("discovered ontology");
                        assert_eq!(
                            stored_origin(&auto),
                            (Some("discovered".into()), None),
                            "{cell}"
                        );
                        assert_eq!(
                            manual_group(&k),
                            manual_before,
                            "{cell}: the manual ontology changed"
                        );
                        let want = if manual_before.is_some() {
                            "manual"
                        } else {
                            "auto-discovered"
                        };
                        assert_eq!(got["source"], want, "{cell}");
                        return;
                    }
                    let want = match (op, base) {
                        ("publish", _) => hybrid.clone(),
                        (_, Base::None) | (_, Base::Manual) => manual.clone(),
                        (_, Base::ManualInferred) => (Some("manual".into()), Some(true)),
                        (_, Base::Hybrid) | (_, Base::Discovered) => hybrid.clone(),
                    };
                    let ko =
                        manual_group(&k).unwrap_or_else(|| panic!("{cell}: no manual ontology"));
                    assert_eq!(stored_origin(&ko), want, "{cell}");
                    assert_eq!(
                        got["source"], "manual",
                        "{cell}: a hybrid ontology still reports manual"
                    );
                    assert_eq!(
                        got["koid"],
                        ko.koid.to_hex(),
                        "{cell}: selection picks the saved one"
                    );
                    assert_eq!(got["origin"], json!(want.0), "{cell}");
                    assert_eq!(
                        got["origin_inferred"],
                        json!(want.1.unwrap_or(false)),
                        "{cell}"
                    );
                });
            }
        }
    }

    #[test]
    fn source_field_keeps_its_two_values() {
        for base in BASES {
            let tag = format!("source-{base:?}").to_lowercase();
            let (k, crm, shop) = (kernel(), crm_db(&tag), shop_db(&tag));
            two_sources(&crm, &shop, || {
                make_base(&k, base);
                let got = crate::tools::tool_get_ontology(&k, &json!({})).unwrap();
                let want = match base {
                    Base::None => J::Null,
                    Base::Discovered => json!("auto-discovered"),
                    _ => json!("manual"),
                };
                assert_eq!(got["source"], want, "{base:?}: {got}");
            });
        }
    }

    #[test]
    fn an_inferred_origin_is_reported_with_its_diagnostic() {
        let (k, crm, shop) = (kernel(), crm_db("inferred"), shop_db("inferred"));
        two_sources(&crm, &shop, || {
            make_base(&k, Base::ManualInferred);
            let got = crate::tools::tool_get_ontology(&k, &json!({})).unwrap();
            assert_eq!(
                (got["origin"].as_str(), got["origin_inferred"].as_bool()),
                (Some("manual"), Some(true))
            );
            assert_eq!(got["diagnostics"][0]["code"], "ONT-MIGRATE-001", "{got}");
            // a REST save keeps it marked; a publish records the operation's origin
            rest_save(&k);
            let got = crate::tools::tool_get_ontology(&k, &json!({})).unwrap();
            assert_eq!(got["origin_inferred"], true, "{got}");
            publish(&k);
            let got = crate::tools::tool_get_ontology(&k, &json!({})).unwrap();
            assert_eq!(
                (got["origin"].as_str(), got["origin_inferred"].as_bool()),
                (Some("hybrid"), Some(false))
            );
            assert!(
                got.get("diagnostics")
                    .is_none_or(|d| d.as_array().is_some_and(|a| a.is_empty())),
                "{got}"
            );
        });
    }

    #[test]
    fn selection_precedence_is_unchanged_for_every_legacy_shape() {
        // selection reads the tag and the commit order, never the origin keys
        let shapes: [&[(bool, Option<&str>)]; 6] = [
            &[(false, None)],
            &[(true, None)],
            &[(false, None), (true, None)],
            &[(true, None), (false, None)],
            &[(true, Some("manual")), (false, Some("discovered"))],
            &[
                (false, Some("hybrid")),
                (false, None),
                (true, Some("manual")),
            ],
        ];
        for (i, shape) in shapes.iter().enumerate() {
            let k = kernel();
            let mut koids = Vec::new();
            for (tagged, origin) in shape.iter() {
                let mut d = plain_def();
                if let Some(o) = origin {
                    d["origin"] = json!(o);
                }
                let tags: Vec<&str> = if *tagged {
                    vec!["auto-discovered"]
                } else {
                    vec![]
                };
                let r = crate::tools::tool_remember(
                    &k.clone_handle().with_ungoverned_ontology_writes(true),
                    &json!({"subject": "admin", "roles": ["admin"], "type_name": "Ontology", "tags": tags, "properties": d}),
                )
                .unwrap();
                koids.push((r["koid"].as_str().unwrap().to_string(), *tagged));
            }
            // the old rule: the newest untagged, else the newest tagged
            let want = koids
                .iter()
                .rev()
                .find(|(_, tagged)| !tagged)
                .or_else(|| koids.iter().rev().find(|(_, tagged)| *tagged))
                .map(|(koid, tagged)| {
                    (
                        koid.clone(),
                        if *tagged { "auto-discovered" } else { "manual" },
                    )
                });
            let got =
                crate::http::active_ontology_for(&k, None).map(|(ko, s)| (ko.koid.to_hex(), s));
            assert_eq!(got, want, "shape {i}");
        }
    }

    #[test]
    fn publishing_over_a_newer_ontology_is_refused() {
        let (k, crm, shop) = (kernel(), crm_db("newer"), shop_db("newer"));
        two_sources(&crm, &shop, || {
            // a newer server stored the active ontology with a schema version this build can't write
            let newer = k
                .clone_handle()
                .with_known_ontology_schema(3)
                .with_ungoverned_ontology_writes(true);
            crate::tools::tool_remember(
                &newer,
                &json!({
                    "subject": "admin", "roles": ["admin"], "type_name": "Ontology",
                    "tags": ["auto-discovered"],
                    "properties": {"namespace": "n", "version": "1.0", "schema_version": 3,
                                   "classes": [{"name": "Legacy"}]},
                }),
            )
            .expect("the newer server stores it");
            drop(newer);
            let count = |k: &Kernel| {
                k.scan_by_type(
                    &crate::Subject::with_roles("a", &["admin"]),
                    crate::ONTOLOGY_TYPE,
                )
                .unwrap()
                .len()
            };
            let before = count(&k);
            discover(&k, "crm");
            let p = tool_sources_ontology(&k, &json!({"sources": ["crm"], "preview": true}), "x")
                .expect("a preview reads the newer ontology");
            let pin = json!({"expected_version": p["active_version"]});
            let err = tool_sources_ontology(&k, &apply_args(&p, pin), "x")
                .expect_err("publishing would overwrite what the newer server stored");
            assert!(err.contains("ONT-CODEC-001"), "{err}");
            assert_eq!(count(&k), before, "a refused publish wrote an ontology");
        });
    }

    fn seed_object(k: &Kernel, type_name: &str, name: &str) {
        use crate::{
            ExtensionMap, Metadata, Origin, PropertyMap, ReferentialPolicy, RememberRequest, Value,
        };
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.into()));
        k.remember(RememberRequest {
            context: crate::Subject::with_roles("seed", &["admin"]).into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: type_name.into(),
                tenant: None,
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
        .unwrap();
    }

    #[test]
    fn a_link_name_on_another_class_is_added_and_a_clash_on_one_class_is_reported() {
        let existing = json!({"namespace": "sources", "version": "1.0",
            "classes": [], "property_defs": [], "mappings": [],
            "relationships": [{"name": "owns", "domain": "Account", "range": "Device"}]});
        let draft = json!({"namespace": "sources", "version": "1.0",
        "classes": [], "property_defs": [], "mappings": [],
        "relationships": [
            {"name": "owns", "domain": "Account", "range": "Device"},
            {"name": "owns", "domain": "Customer", "range": "Order"},
            {"name": "owns", "domain": "Account", "range": "Order"},
        ]});
        let m = merge(Some(&existing), &draft);
        assert_eq!(
            m.definition["relationships"],
            json!([
                {"name": "owns", "domain": "Account", "range": "Device"},
                {"name": "owns", "domain": "Customer", "range": "Order"},
            ]),
            "a name on another class is its own relationship"
        );
        let reported: Vec<&String> = m
            .warnings
            .iter()
            .filter(|w| w.contains("ONT-REL-003"))
            .collect();
        assert_eq!(reported.len(), 1, "{:?}", m.warnings);
        assert!(
            reported[0].contains("owns")
                && reported[0].contains("Account")
                && reported[0].contains("Order"),
            "{reported:?}"
        );
    }

    fn merge_fixture(description: &str, with_mapping: bool) -> (J, J) {
        let class =
            |d: &str, props: J| json!({"name": "Customer", "description": d, "properties": props});
        let mut existing = json!({
            "namespace": "n", "version": "1",
            "classes": [class(description, json!(["note"]))],
            "relationships": [], "property_defs": [], "mappings": [],
        });
        if with_mapping {
            existing["mappings"] = json!([{"source": "crm", "physical_type": "crm:customers", "class": "Customer", "property_map": {}}]);
        }
        let draft = json!({
            "namespace": "n", "version": "1",
            "classes": [class("Discovered from crm.customers", json!(["email"]))],
            "relationships": [], "property_defs": [],
            "mappings": [{"source": "crm", "physical_type": "crm:customers", "class": "Customer", "property_map": {}}],
        });
        (existing, draft)
    }

    #[test]
    fn a_human_class_that_borrows_the_discovery_phrase_is_never_refreshed() {
        // the phrase alone must not hand a human's class to discovery
        for text in [
            "Discovered from the CRM team's spreadsheet",
            "Discovered from crm.customers",
            "Discovered from",
        ] {
            let (existing, draft) = merge_fixture(text, false);
            let m = merge(Some(&existing), &draft);
            assert!(
                m.refreshed.is_empty(),
                "{text:?}: refreshed {:?}",
                m.refreshed
            );
            let c = &m.definition["classes"][0];
            assert_eq!(c["description"], text, "description rewritten for {text:?}");
            assert_eq!(
                c["properties"],
                json!(["note"]),
                "properties changed for {text:?}"
            );
            assert!(
                m.warnings
                    .iter()
                    .any(|w| w.contains("not written by discovery")),
                "{text:?}: {:?}",
                m.warnings
            );
        }
    }

    #[test]
    fn a_class_discovery_wrote_still_refreshes() {
        // the description names the container and a mapping ties it to the class
        let (existing, draft) = merge_fixture("Discovered from crm.customers", true);
        let m = merge(Some(&existing), &draft);
        assert_eq!(m.refreshed, vec!["Customer".to_string()]);
        assert_eq!(
            m.definition["classes"][0]["properties"],
            json!(["note", "email"])
        );
    }

    // ---- every writer keeps the definition sections it does not own ----

    type Sections = (
        Vec<aikoql_kernel::TermDef>,
        Vec<aikoql_kernel::MetricDef>,
        Vec<aikoql_kernel::DimensionDef>,
        Vec<aikoql_kernel::RuleDef>,
        Vec<aikoql_kernel::ConstraintDef>,
    );

    fn sections(def: &aikoql_kernel::OntologyDef) -> Sections {
        (
            def.terms.clone(),
            def.metrics.clone(),
            def.dimensions.clone(),
            def.rules.clone(),
            def.constraints.clone(),
        )
    }

    /// A metric, term, dimension, rule and constraint over `class.name`.
    fn add_sections(def: &mut aikoql_kernel::OntologyDef, class: &str) {
        use aikoql_kernel::knowledge::metric::AggFunc;
        use aikoql_kernel::*;
        let props = &mut def.classes.get_mut(class).expect("the class").properties;
        if !props.iter().any(|p| p == "name") {
            props.push("name".into());
        }
        def.property_defs.entry("name".into()).or_insert_with(|| {
            aikoql_kernel::knowledge::ontology::PropertyDef {
                name: "name".into(),
                value_type: "Text".into(),
                nullable: true,
                ..Default::default()
            }
        });
        let name = SemanticRef::Property {
            class: class.into(),
            property: "name".into(),
        };
        def.metrics.push(MetricDef {
            id: "how_many".into(),
            name: "How many".into(),
            aliases: vec![],
            description: None,
            expression: MetricExpr::Agg {
                func: AggFunc::Count,
                arg: Box::new(MetricExpr::Property {
                    class: class.into(),
                    property: "name".into(),
                }),
                filter: None,
            },
            grain: vec![SemanticRef::Class(class.into())],
            dimensions: vec!["by_name".into()],
            filters: vec![],
            unit: None,
            aggregation: Some(Aggregation::Additive),
            time: None,
            on_empty: Some(OnEmpty::Zero),
            evidence_refs: vec![],
            certification: None,
            status: DefinitionStatus::Draft,
        });
        def.dimensions.push(DimensionDef {
            id: "by_name".into(),
            name: "By name".into(),
            aliases: vec![],
            description: None,
            property: name.clone(),
            levels: vec![],
            unit: None,
            evidence_refs: vec![],
            status: DefinitionStatus::Draft,
        });
        def.terms.push(TermDef {
            id: "headcount".into(),
            label: "Headcount".into(),
            aliases: vec![],
            description: None,
            refers_to: SemanticRef::Metric("how_many".into()),
            locale: None,
            domain: None,
            evidence_refs: vec![],
            status: DefinitionStatus::Draft,
        });
        def.constraints.push(ConstraintDef {
            id: "named".into(),
            check: ConstraintCheck::Required { property: name },
            severity: ConstraintSeverity::Warning,
            status: DefinitionStatus::Draft,
        });
        def.rules.push(RuleDef {
            id: "every_one_named".into(),
            name: "Every one is named".into(),
            statement: "Every one has a name.".into(),
            applies_to: SemanticRef::Class(class.into()),
            constraints: vec!["named".into()],
            status: DefinitionStatus::Draft,
        });
    }

    fn def_json(def: &aikoql_kernel::OntologyDef) -> J {
        crate::helpers::value_to_json(&aikoql_kernel::Value::Map(def.to_property_map()))
    }

    #[test]
    fn every_writer_keeps_the_definition_sections() {
        let (k, crm, shop) = (kernel(), crm_db("sections"), shop_db("sections"));
        two_sources(&crm, &shop, || {
            let mut def = aikoql_kernel::OntologyDef {
                namespace: "acme".into(),
                version: "1".into(),
                ..Default::default()
            };
            def.classes.insert(
                "Widget".into(),
                aikoql_kernel::ClassDef {
                    name: "Widget".into(),
                    properties: vec!["name".to_string()],
                    ..Default::default()
                },
            );
            add_sections(&mut def, "Widget");
            assert_eq!(def.diagnostics(), vec![], "the fixture is clean");
            let want = sections(&def);
            crate::tools::tool_save_ontology(&k, &json!({"definition": def_json(&def)}))
                .expect("saved");
            assert_eq!(sections(&manual(&k).unwrap().1), want, "a save");
            rest_save(&k);
            assert_eq!(sections(&manual(&k).unwrap().1), want, "a Studio resave");
            publish(&k);
            let (ko, published) = manual(&k).unwrap();
            assert!(
                published.classes.contains_key("Customer"),
                "the publish ran"
            );
            assert_eq!(sections(&published), want, "a source publish");
            crate::tools::tool_discover_ontology(&k, &json!({})).unwrap();
            let (after, rediscovered) = manual(&k).unwrap();
            assert_eq!(
                after.version, ko.version,
                "rediscovery never writes the manual one"
            );
            assert_eq!(sections(&rediscovered), want, "a rediscovery");
        });
    }

    fn discovered(k: &Kernel) -> (aikoql_kernel::KnowledgeObject, aikoql_kernel::OntologyDef) {
        let ko = k
            .scan_by_type(
                &crate::Subject::with_roles("a", &["admin"]),
                crate::ONTOLOGY_TYPE,
            )
            .unwrap()
            .into_iter()
            .find(|ko| ko.metadata.tags.iter().any(|t| t == "auto-discovered"))
            .expect("a discovered ontology");
        let def = aikoql_kernel::OntologyDef::from_ko(&ko).unwrap();
        (ko, def)
    }

    #[test]
    fn rediscovery_over_a_discovered_ontology_it_cannot_read_is_refused_and_writes_nothing() {
        use crate::{ExtensionMap, Origin, ReferentialPolicy, RememberRequest, Value};
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        seed_object(&k, "Widget", "w-1");
        crate::tools::tool_discover_ontology(&k, &json!({})).unwrap();
        // the discovered ontology is damaged (a class that is not a map): what it held cannot be read
        let (ko, _) = discovered(&k);
        let mut props = ko.properties.clone();
        props.insert(
            "classes".into(),
            Value::List(vec![Value::Text("CANARY-7f3a".into())]),
        );
        let raw = k
            .clone_handle()
            .with_ungoverned_ontology_writes(true)
            .with_unvalidated_ontology_writes(true);
        raw.remember(RememberRequest {
            context: crate::Subject::with_roles("a", &["admin"]).into(),
            koid: Some(ko.koid),
            expected_version: Some(ko.version),
            idempotency_key: None,
            metadata: ko.metadata.clone(),
            properties: props,
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: None,
            referential_policy: ReferentialPolicy::default(),
        })
        .expect("stored as it is");
        drop(raw);
        let count = || {
            k.scan_by_type(
                &crate::Subject::with_roles("a", &["admin"]),
                crate::ONTOLOGY_TYPE,
            )
            .unwrap()
            .iter()
            .map(|ko| (ko.koid, ko.version))
            .collect::<Vec<_>>()
        };
        let before = count();
        seed_object(&k, "Gadget", "g-1");
        // replacing it would drop whatever definitions it held, unseen: refused, by code, no value
        let err = crate::tools::tool_discover_ontology(&k, &json!({}))
            .expect_err("rediscovery over an unreadable ontology");
        assert!(err.contains("cannot be read"), "{err}");
        assert!(!err.contains("CANARY"), "{err}");
        assert_eq!(count(), before, "a refused rediscovery wrote an ontology");
    }

    #[test]
    fn rediscovery_keeps_the_discovered_ontologys_sections_while_they_still_hold() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let admin = crate::Subject::with_roles("a", &["admin"]);
        // nothing to discover: nothing is written, and nothing fails
        let out = crate::tools::tool_discover_ontology(&k, &json!({})).expect("no error");
        assert_eq!(out["saved"], false, "{out}");
        seed_object(&k, "Widget", "w-1");
        crate::tools::tool_discover_ontology(&k, &json!({})).unwrap();
        // someone adds definitions to the discovered ontology itself
        let (ko, mut def) = discovered(&k);
        add_sections(&mut def, "Widget");
        let want = sections(&def);
        k.publish_ontology(aikoql_kernel::knowledge::governance::Publication::direct(
            admin.clone(),
            Some(ko.koid),
            ko.version,
            ko.metadata.clone(),
            def.to_property_map(),
        ))
        .unwrap();
        // new objects: discovery writes a new definition, and keeps the sections
        seed_object(&k, "Gadget", "g-1");
        let out = crate::tools::tool_discover_ontology(&k, &json!({})).unwrap();
        assert_eq!(out["changed"], true, "{out}");
        assert_eq!(out["sections_dropped"], false, "{out}");
        let (_, def) = discovered(&k);
        assert!(def.classes.contains_key("Gadget"));
        assert_eq!(sections(&def), want);
        // the class they read is gone: the new definition is written without them, and says so
        for (id, _, _, _) in k.scan_heads().unwrap() {
            let ko = k.get(admin.clone(), &id).unwrap();
            if ko.metadata.type_name == "Widget" {
                k.forget(
                    admin.clone(),
                    &id,
                    aikoql_kernel::ForgetMode::Tombstone,
                    None,
                    None,
                )
                .unwrap();
            }
        }
        let out = crate::tools::tool_discover_ontology(&k, &json!({})).unwrap();
        assert_eq!(out["changed"], true, "{out}");
        assert_eq!(out["sections_dropped"], true, "{out}");
        let (_, def) = discovered(&k);
        assert!(!def.classes.contains_key("Widget"));
        assert_eq!(sections(&def), Sections::default());
    }

    #[test]
    fn p12_rediscovery_does_not_silently_overwrite_identity_or_links_without_override() {
        let have = with_links(
            onto("Discovered from s.t", Some(vec!["id"])),
            vec![lk("for_account", "account_id")],
        );
        let mut draft = draft_with(Some(vec!["alt_id"]));
        draft["mappings"][0]["links"] = J::Array(vec![lk("for_account", "alt_account_id")]);
        let empty_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let empty_pairs: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let m = merge_with_overrides(Some(&have), &draft, &empty_ids, &empty_pairs, &empty_pairs);
        assert_eq!(
            m.definition["mappings"][0]["identity"],
            json!(["id"]),
            "identity must not be silently overwritten on rediscovery"
        );
        assert_eq!(
            m.definition["mappings"][0]["links"],
            json!([lk("for_account", "account_id")]),
            "link must not be silently overwritten on rediscovery"
        );
        assert!(
            m.warnings.iter().any(|w| w.contains("kept as is")),
            "expected warning: {:?}",
            m.warnings
        );
        // With explicit override, discovery-owned class updates cleanly.
        let id_ovr = std::collections::HashSet::from(["s:t".to_string()]);
        let lk_ovr =
            std::collections::HashSet::from([("s:t".to_string(), "for_account".to_string())]);
        let m2 = merge_with_overrides(Some(&have), &draft, &id_ovr, &lk_ovr, &empty_pairs);
        assert_eq!(m2.definition["mappings"][0]["identity"], json!(["alt_id"]));
        assert_eq!(
            m2.definition["mappings"][0]["links"],
            json!([lk("for_account", "alt_account_id")])
        );
    }

    #[test]
    fn red_team_explicit_override_preserves_dangling_policy_and_extra() {
        let mut orig_link = lk("for_account", "account_id");
        orig_link["dangling_policy"] = json!("reject");
        orig_link["custom_ext"] = json!("keep_me");
        let have = with_links(onto("Discovered from s.t", None), vec![orig_link]);
        let mut draft = draft_with(None);
        draft["mappings"][0]["links"] = J::Array(vec![lk("for_account", "new_account_id")]);
        let empty_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let empty_pairs: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let lk_ovr =
            std::collections::HashSet::from([("s:t".to_string(), "for_account".to_string())]);
        let m = merge_with_overrides(Some(&have), &draft, &empty_ids, &lk_ovr, &empty_pairs);
        let got = &m.definition["mappings"][0]["links"][0];
        assert_eq!(got["column"], json!("new_account_id"));
        assert_eq!(got["dangling_policy"], json!("reject"));
        assert_eq!(got["custom_ext"], json!("keep_me"));
    }

    #[test]
    fn rejects_unknown_action_argument_instead_of_previewing() {
        let k = kernel();
        let err = run(&k, &json!({"sources": ["crm"], "action": "publish"})).unwrap_err();
        assert!(err.contains("unknown argument 'action'"), "got: {err}");
        assert!(err.contains("preview: false"), "got: {err}");
    }
}
