//! Ontology governance in the server: what a change affects outside the ontology.

use crate::{Kernel, Subject, Value};
use aikoql_kernel::knowledge::evolution::{Change, ChangeKind};
use aikoql_kernel::knowledge::governance::Dependent;
use std::collections::{BTreeMap, BTreeSet};

/// Saved artefacts by kind: the stored type and the fields holding query or prompt text.
const ARTEFACTS: &[(&str, &str, &[&str])] = &[
    ("view", "aikoql:view", &["query"]),
    ("report", "aikoql:report", &["template", "parameters"]),
    ("agent", "aikoql:agent", &["prompt", "skills", "tools"]),
    ("program", "aikoql:program", &["body"]),
    ("workflow", "aikoql:workflow", &["steps"]),
    ("benchmark", "aikoql:benchmark", &["target_query"]),
];

/// A trigger names the one class it fires on.
const TRIGGER: (&str, &str, &str) = ("trigger", "aikoql:trigger", "type_filter");

/// The most dependents one impact report lists.
pub(crate) const MAX_DEPENDENTS: usize = 500;
/// The most characters of one field that are read for names.
const MAX_TEXT: usize = 64 * 1024;

/// The name a query would use for a changed element, if it is one a query can name.
fn element_name(c: &Change) -> Option<String> {
    let base = c.element.split(" #").next().unwrap_or(&c.element);
    let name = match c.section {
        "relationships" => base.split(" on ").next()?,
        "mappings" => base.rsplit(" as ").next()?,
        "classes" | "property_defs" | "terms" | "metrics" | "dimensions" | "rules"
        | "constraints" => base,
        _ => return None,
    };
    Some(name.to_lowercase())
}

/// The words of `text` as the query language reads them: identifiers and keywords, never the
/// inside of a string or a comment. A field holding JSON is read string by string.
fn words(text: &str, out: &mut BTreeSet<String>) {
    use aikoql_compiler::parser::lexer::{Lexer, Token};
    fn lex(s: &str, out: &mut BTreeSet<String>) {
        let cut: String = s.chars().take(MAX_TEXT).collect();
        let mut lx = Lexer::new(&cut);
        // every token consumes at least one character, and an error token is skipped
        for _ in 0..=cut.chars().count() {
            match lx.next_token() {
                Token::Eof => break,
                _ => {
                    if let Some(w) = lx.last_word.take() {
                        out.insert(w.to_lowercase());
                    }
                }
            }
        }
    }
    fn strings(v: &serde_json::Value, out: &mut BTreeSet<String>) {
        match v {
            serde_json::Value::String(s) => lex(s, out),
            serde_json::Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
            serde_json::Value::Object(o) => o.values().for_each(|x| strings(x, out)),
            _ => {}
        }
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(v @ (serde_json::Value::Array(_) | serde_json::Value::Object(_))) => strings(&v, out),
        _ => lex(text, out),
    }
}

fn field_text(props: &crate::PropertyMap, key: &str) -> Option<String> {
    match props.get(key) {
        Some(Value::Text(t)) => Some(t.clone()),
        Some(v @ (Value::Map(_) | Value::List(_))) => {
            Some(crate::helpers::value_to_json(v).to_string())
        }
        _ => None,
    }
}

/// The saved views, reports, agents, programs, workflows, triggers and benchmarks `subject` can
/// read that use an element `changes` removed or changed, and whether the list was cut. A name is
/// matched as the query language reads it, ignoring case, so a use is reported rather than missed.
pub(crate) fn dependents(
    k: &Kernel,
    subject: &Subject,
    changes: &[Change],
) -> Result<(Vec<Dependent>, bool), String> {
    let mut changed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for c in changes.iter().filter(|c| c.kind != ChangeKind::Added) {
        if let Some(name) = element_name(c) {
            changed
                .entry(name)
                .or_default()
                .insert(format!("{}/{}", c.section, c.element));
        }
    }
    if changed.is_empty() {
        return Ok((vec![], false));
    }
    let mut found = Vec::new();
    let mut record = |kind: &str, ko: &crate::KnowledgeObject, names: &BTreeSet<String>| {
        let uses: BTreeSet<String> = names
            .iter()
            .filter_map(|n| changed.get(n))
            .flatten()
            .cloned()
            .collect();
        if !uses.is_empty() {
            found.push(Dependent {
                kind: kind.into(),
                koid: ko.koid,
                uses: uses.into_iter().collect(),
            });
        }
    };
    for (kind, ty, fields) in ARTEFACTS {
        for ko in k.scan_by_type(subject, ty).map_err(|e| e.to_string())? {
            let mut names = BTreeSet::new();
            for f in *fields {
                if let Some(t) = field_text(&ko.properties, f) {
                    words(&t, &mut names);
                }
            }
            record(kind, &ko, &names);
        }
    }
    let (kind, ty, field) = TRIGGER;
    for ko in k.scan_by_type(subject, ty).map_err(|e| e.to_string())? {
        if let Some(Value::Text(t)) = ko.properties.get(field) {
            record(kind, &ko, &BTreeSet::from([t.to_lowercase()]));
        }
    }
    found.sort_by(|a, b| (&a.kind, a.koid).cmp(&(&b.kind, b.koid)));
    let cut = found.len() > MAX_DEPENDENTS;
    found.truncate(MAX_DEPENDENTS);
    Ok((found, cut))
}

/// POST /api/v1/ontology/rollback, MCP `rollback_ontology`: publish the content of an earlier
/// version of the scope's saved ontology as its next version. It is checked and versioned like any
/// save, against the current head named by `expected_version`; no earlier version changes.
#[allow(dead_code)] // routed with the REST and MCP surfaces
pub(crate) fn tool_rollback_ontology(k: &Kernel, args: &crate::J) -> Result<crate::J, String> {
    crate::session::reject_empty_tenant(args)?;
    let tenant = args.get("tenant").and_then(|t| t.as_str());
    let to = args
        .get("to_version")
        .and_then(|v| v.as_u64())
        .ok_or("missing argument: to_version (the version to reinstate)")?;
    let (head, _) = crate::http::active_ontology_for(k, tenant)
        .filter(|(_, source)| *source == "manual")
        .ok_or("no saved ontology in this scope to roll back")?;
    if to == 0 || to >= head.version {
        return Err(format!(
            "to_version must name an earlier version than the current {}",
            head.version
        ));
    }
    let mut subject = crate::session::subject_of(args);
    subject.tenant = tenant.map(str::to_string);
    let earlier = k
        .history(subject, &head.koid)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|(_, ko)| ko.version == to)
        .map(|(_, ko)| ko)
        .ok_or_else(|| format!("version {to} of this ontology does not exist"))?;
    let mut content = earlier.properties;
    // the server sets these again for the new version
    for key in ["semantic_version", "origin", "origin_inferred"] {
        content.remove(key);
    }
    let mut save = args.clone();
    save["definition"] = crate::helpers::value_to_json(&Value::Map(content));
    crate::tools::save_ontology(k, &save, crate::tools::SaveOp::Rollback(to))
}

#[cfg(test)]
mod tests {
    use crate::sources::testkit::kernel;
    use crate::tools::{tool_deploy_trigger, tool_deploy_view, tool_save_ontology};
    use crate::{Kernel, Value, KOID};
    use serde_json::json;

    fn admin(tenant: Option<&str>) -> serde_json::Value {
        let mut a = json!({"subject": "admin", "roles": ["admin"]});
        if let Some(t) = tenant {
            a["tenant"] = json!(t);
        }
        a
    }

    fn with(base: &serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
        let mut a = base.clone();
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        a
    }

    fn view(k: &Kernel, tenant: Option<&str>, name: &str, query: &str) -> String {
        tool_deploy_view(
            k,
            &with(&admin(tenant), json!({"name": name, "query": query})),
        )
        .unwrap()["koid"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn save(
        k: &Kernel,
        tenant: Option<&str>,
        classes: &[&str],
        expected: Option<u64>,
    ) -> serde_json::Value {
        let classes: Vec<_> = classes.iter().map(|c| json!({"name": c})).collect();
        let mut a = with(
            &admin(tenant),
            json!({"definition": {"namespace": "shop", "version": "1", "classes": classes}}),
        );
        if let Some(v) = expected {
            a["expected_version"] = json!(v);
        }
        tool_save_ontology(k, &a).unwrap()
    }

    /// `(kind, koid, uses)` of every dependent in the impact report `out` names.
    fn reported(k: &Kernel, out: &serde_json::Value) -> (Vec<(String, String, Vec<String>)>, bool) {
        let id = KOID::from_hex(out["impact"].as_str().unwrap()).unwrap();
        let ko = k
            .get(crate::Subject::with_roles("admin", &["admin"]), &id)
            .unwrap();
        let Some(Value::List(deps)) = ko.properties.get("dependents") else {
            panic!("dependents")
        };
        let text = |v: Option<&Value>| match v {
            Some(Value::Text(t)) => t.clone(),
            other => panic!("{other:?}"),
        };
        let deps = deps
            .iter()
            .map(|d| {
                let Value::Map(m) = d else {
                    panic!("a dependent")
                };
                let Some(Value::List(uses)) = m.get("uses") else {
                    panic!("uses")
                };
                (
                    text(m.get("kind")),
                    text(m.get("koid")),
                    uses.iter().map(|u| text(Some(u))).collect(),
                )
            })
            .collect();
        let cut = matches!(
            ko.properties.get("dependents_truncated"),
            Some(Value::Bool(true))
        );
        (deps, cut)
    }

    /// A view and a trigger that use a removed class are named in the impact report; a view that
    /// does not, or that only mentions the name inside a string, is not.
    #[test]
    fn the_impact_names_what_a_change_breaks() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let first = save(&k, None, &["Customer", "Order"], None);
        let uses = view(&k, None, "big_customers", "MATCH Customer RETURN *");
        let unrelated = view(&k, None, "orders", "MATCH Order RETURN *");
        let quoted = view(
            &k,
            None,
            "quoted",
            "MATCH Order WHERE note = \"Customer\" RETURN *",
        );
        let program = view(&k, None, "program", "MATCH Order RETURN *");
        let trigger = tool_deploy_trigger(
            &k,
            &with(
                &admin(None),
                json!({"name": "on_customer", "event_kind": "created", "type_filter": "Customer", "program_koid": program}),
            ),
        )
        .unwrap()["koid"]
            .as_str()
            .unwrap()
            .to_string();
        let next = save(&k, None, &["Order"], first["version"].as_u64());
        let (deps, cut) = reported(&k, &next);
        assert!(!cut);
        let mut named: Vec<_> = deps
            .iter()
            .map(|(kind, koid, _)| (kind.clone(), koid.clone()))
            .collect();
        named.sort();
        let mut want = vec![("trigger".to_string(), trigger), ("view".to_string(), uses)];
        want.sort();
        assert_eq!(named, want, "{deps:?}");
        assert!(
            deps.iter()
                .all(|(_, _, u)| u == &vec!["classes/Customer".to_string()]),
            "{deps:?}"
        );
        assert!(!deps
            .iter()
            .any(|(_, koid, _)| *koid == unrelated || *koid == quoted));
        let impact = KOID::from_hex(next["impact"].as_str().unwrap()).unwrap();
        let ko = k
            .get(crate::Subject::with_roles("admin", &["admin"]), &impact)
            .unwrap();
        assert!(
            matches!(ko.properties.get("diagnostics"), Some(Value::List(c)) if c.contains(&Value::Text("ONT-COMPAT-003".into()))),
            "a broken dependent is reported"
        );
    }

    /// Rediscovery reports what its change breaks too: a class gone from the store takes it out of
    /// the discovered ontology, and the view that reads it is named in the impact report.
    #[test]
    fn a_rediscovery_names_what_it_breaks() {
        use crate::tools::tool_discover_ontology;
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let root = crate::Subject::with_roles("admin", &["admin"]);
        let store = |ty: &str| {
            let mut r = crate::RememberRequest::create(
                root.clone(),
                crate::Metadata {
                    type_name: ty.into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
            );
            r.properties
                .insert("name".into(), Value::Text(format!("a {ty}")));
            k.remember(r).unwrap().koid
        };
        let customer = store("Customer");
        store("Order");
        let first = tool_discover_ontology(&k, &admin(None)).unwrap();
        assert_eq!(first["saved"], true, "{first}");
        let uses = view(&k, None, "big_customers", "MATCH Customer RETURN *");
        k.forget(
            root.clone(),
            &customer,
            crate::ForgetMode::Tombstone,
            None,
            None,
        )
        .unwrap();
        let next = tool_discover_ontology(&k, &admin(None)).unwrap();
        assert_eq!(next["changed"], true, "{next}");
        let (deps, _) = reported(&k, &next);
        assert_eq!(
            deps,
            vec![(
                "view".to_string(),
                uses,
                // the class and the native mapping discovery wrote for it both went
                vec![
                    "classes/Customer".to_string(),
                    "mappings/native as Customer".to_string()
                ]
            )],
        );
    }

    /// A rename keeps the old name as an alias, but queries do not resolve aliases yet: the view
    /// that reads the old name is still reported as broken.
    #[test]
    fn a_rename_still_names_the_readers_of_the_old_name() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let first = save(&k, None, &["Customer", "Order"], None);
        let uses = view(&k, None, "big_customers", "MATCH Customer RETURN *");
        let a = with(
            &admin(None),
            json!({"expected_version": first["version"], "definition": {
                "namespace": "shop", "version": "1",
                "classes": [{"name": "Client"}, {"name": "Order"}],
                "terms": [{"id": "customer", "label": "Customer", "refers_to": {"kind": "class", "class": "Client"},
                           "status": "deprecated"}]}}),
        );
        let next = tool_save_ontology(&k, &a).unwrap();
        assert!(
            next["semantic_version"]
                .as_str()
                .is_some_and(|v| v.starts_with("2.")),
            "{next}"
        );
        let (deps, _) = reported(&k, &next);
        assert!(
            deps.iter()
                .any(|(kind, koid, _)| kind == "view" && *koid == uses),
            "{deps:?}"
        );
    }

    /// A tenant's impact report never names another tenant's views.
    #[test]
    fn the_impact_never_names_another_tenants_views() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let first = save(&k, Some("acme"), &["Customer", "Order"], None);
        let own = view(&k, Some("acme"), "mine", "MATCH Customer RETURN *");
        let other = view(&k, Some("globex"), "theirs", "MATCH Customer RETURN *");
        let next = save(&k, Some("acme"), &["Order"], first["version"].as_u64());
        let (deps, _) = reported(&k, &next);
        let koids: Vec<_> = deps.iter().map(|(_, koid, _)| koid.clone()).collect();
        assert!(koids.contains(&own), "{deps:?}");
        assert!(!koids.contains(&other), "another tenant's view: {deps:?}");
    }

    /// Seeded fuzz: any text, JSON or not, with quotes, comments and any characters, is read without
    /// a panic, and never reports a word that only appears inside a string.
    #[test]
    fn the_word_reader_takes_any_text() {
        let alphabet: Vec<char> = "ab Zq_\"'{}[]:,-/*#\n\\é😀0".chars().collect();
        // a seeded linear congruential generator: the same rounds every run
        let mut state: u64 = 0x0060_7e44;
        let mut next = |n: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize % n
        };
        for round in 0..3000 {
            let len = next(200);
            let text: String = (0..len).map(|_| alphabet[next(alphabet.len())]).collect();
            let mut out = std::collections::BTreeSet::new();
            super::words(&text, &mut out);
            let quoted = format!("MATCH a WHERE b = \"zqhidden{round}\" RETURN *");
            let mut out = std::collections::BTreeSet::new();
            super::words(&quoted, &mut out);
            assert!(
                !out.iter().any(|w| w.starts_with("zqhidden")),
                "round {round}: {out:?}"
            );
        }
    }

    /// The list is bounded, and the report says it was cut.
    #[test]
    fn the_dependents_list_is_bounded() {
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let first = save(&k, None, &["Customer", "Order"], None);
        for i in 0..=super::MAX_DEPENDENTS {
            view(&k, None, &format!("v{i}"), "MATCH Customer RETURN *");
        }
        let next = save(&k, None, &["Order"], first["version"].as_u64());
        let (deps, cut) = reported(&k, &next);
        assert_eq!(deps.len(), super::MAX_DEPENDENTS);
        assert!(cut);
    }

    /// Every stored version of `koids`, as it reads back: what no later operation may change.
    type Versions = Vec<(String, u64, u64, crate::PropertyMap, crate::Metadata)>;

    fn versions(k: &Kernel, koids: &[KOID]) -> Versions {
        let admin = crate::Subject::with_roles("admin", &["admin"]);
        let mut out = Vec::new();
        for koid in koids {
            for (ts, ko) in k.history(admin.clone(), koid).unwrap() {
                let at = k
                    .get_at(admin.clone(), koid, ts)
                    .expect("readable at its time");
                assert_eq!(at.properties, ko.properties, "get_at and history agree");
                out.push((koid.to_hex(), ts, ko.version, ko.properties, ko.metadata));
            }
        }
        out
    }

    /// A published version, its impact report and its decision read back the same after every
    /// other write path is tried on them, after purge, compaction and a checkpoint, after a later
    /// publication and after a restart.
    #[test]
    fn published_version_never_mutates() {
        use aikoql_kernel::{
            Evidence, EvidenceMethod, ForgetMode, LifecycleState, MergeRequest, Origin,
            SupersedeRequest,
        };
        let _serial = crate::http::ontology_serial();
        let db = std::env::temp_dir().join(format!("aikoql-gov-immutable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db);
        let open = || {
            let engine = std::sync::Arc::new(
                aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).expect("open store"),
            );
            let k = Kernel::open(engine.clone(), std::sync::Arc::new(crate::SystemClock), 0)
                .expect("open kernel");
            (k, engine)
        };
        let (k, engine) = open();
        let mut out = save(&k, None, &["A"], None);
        let koid = KOID::from_hex(out["koid"].as_str().unwrap()).unwrap();
        let mut records = vec![koid];
        for classes in [vec!["A", "B"], vec!["A", "B", "C"], vec!["A", "C"]] {
            records.push(KOID::from_hex(out["impact"].as_str().unwrap()).unwrap());
            records.push(KOID::from_hex(out["decision"].as_str().unwrap()).unwrap());
            out = save(&k, None, &classes, out["version"].as_u64());
        }
        let before = versions(&k, &records);
        assert_eq!(before.iter().filter(|v| v.0 == koid.to_hex()).count(), 4);

        let admin = crate::Subject::with_roles("admin", &["admin"]);
        let ev = || Evidence::new("doc/review.md", EvidenceMethod::DocExtraction);
        for target in &records {
            let head = k.get(admin.clone(), target).unwrap();
            let mut r = aikoql_kernel::RememberRequest::update(
                admin.clone(),
                *target,
                head.metadata.clone(),
            );
            r.properties = head.properties.clone();
            r.properties
                .insert("namespace".into(), Value::Text("changed".into()));
            r.expected_version = Some(head.version);
            let attempts: Vec<(&str, Result<(), String>)> = vec![
                (
                    "remember",
                    k.remember(r.clone()).map(drop).map_err(|e| e.to_string()),
                ),
                (
                    "transact",
                    k.transact(vec![aikoql_kernel::TransactionOp::new(admin.clone(), r)])
                        .map(drop)
                        .map_err(|e| e.to_string()),
                ),
                (
                    "tombstone",
                    k.forget(admin.clone(), target, ForgetMode::Tombstone, None, None)
                        .map(drop)
                        .map_err(|e| e.to_string()),
                ),
                (
                    "erase",
                    k.forget(admin.clone(), target, ForgetMode::Erase, None, None)
                        .map(drop)
                        .map_err(|e| e.to_string()),
                ),
                (
                    "erase_many",
                    k.erase_many(admin.clone(), &[*target])
                        .pop()
                        .unwrap()
                        .1
                        .map(drop)
                        .map_err(|e| e.to_string()),
                ),
                ("supersede", {
                    let mut sup = SupersedeRequest::new(
                        admin.clone(),
                        *target,
                        head.metadata.type_name.clone(),
                    );
                    sup.properties = head.properties.clone();
                    sup.evidence = vec![ev()];
                    k.supersede(sup).map(drop).map_err(|e| e.to_string())
                }),
                ("merge", {
                    let mut m = MergeRequest::new(
                        admin.clone(),
                        head.metadata.type_name.clone(),
                        records[..2].to_vec(),
                    );
                    m.properties = Some(head.properties.clone());
                    m.evidence = vec![ev()];
                    k.merge(m).map(drop).map_err(|e| e.to_string())
                }),
                (
                    "evolve",
                    k.evolve(
                        admin.clone(),
                        target,
                        LifecycleState::Active,
                        Origin::System,
                        None,
                        None,
                    )
                    .map(drop)
                    .map_err(|e| e.to_string()),
                ),
            ];
            for (what, r) in attempts {
                assert!(
                    r.is_err(),
                    "{what} on {} went through",
                    head.metadata.type_name
                );
            }
        }
        use aikoql_storage_v2::engine::StorageAdminApi;
        engine.storage_purge().expect("purge");
        engine.storage_compact().expect("compact");
        engine.storage_checkpoint().expect("checkpoint");
        assert_eq!(
            versions(&k, &records),
            before,
            "a write path or compaction changed history"
        );

        let later = save(&k, None, &["A"], out["version"].as_u64());
        assert_eq!(later["semantic_version"], "3.0.0", "{later}");
        let mut after = versions(&k, &records);
        after.retain(|v| !(v.0 == koid.to_hex() && v.2 == 5));
        assert_eq!(
            after, before,
            "a later publication changed an earlier version"
        );

        drop(k);
        drop(engine);
        let (k, _engine) = open();
        let mut reopened = versions(&k, &records);
        reopened.retain(|v| !(v.0 == koid.to_hex() && v.2 == 5));
        assert_eq!(reopened, before, "history changed across a restart");
        drop(k);
        let _ = std::fs::remove_dir_all(&db);
    }

    fn classes_of(k: &Kernel, koid: &str) -> Vec<String> {
        let ko = k
            .get(
                crate::Subject::with_roles("admin", &["admin"]),
                &KOID::from_hex(koid).unwrap(),
            )
            .unwrap();
        let def = aikoql_kernel::OntologyDef::from_property_map(&ko.properties).unwrap();
        def.classes.keys().cloned().collect()
    }

    /// A rollback is a new version holding an earlier version's content, with its own semantic
    /// version, impact report and decision; every earlier version stays as it was.
    #[test]
    fn rollback_is_new_version() {
        use super::tool_rollback_ontology;
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let v1 = save(&k, None, &["A"], None);
        let v2 = save(&k, None, &["A", "B"], v1["version"].as_u64());
        let v3 = save(&k, None, &["A", "B", "C"], v2["version"].as_u64());
        assert_eq!(v3["semantic_version"], "1.2.0");
        let koid = v1["koid"].as_str().unwrap().to_string();
        let ids = |o: &serde_json::Value| KOID::from_hex(o["impact"].as_str().unwrap()).unwrap();
        let records = [KOID::from_hex(&koid).unwrap(), ids(&v1), ids(&v2), ids(&v3)];
        let before = versions(&k, &records);

        let refused = |a: serde_json::Value, what: &str| {
            let e = tool_rollback_ontology(&k, &with(&admin(None), a)).expect_err(what);
            assert!(!e.is_empty(), "{what}");
        };
        refused(json!({"to_version": 1}), "names no expected version");
        refused(
            json!({"to_version": 1, "expected_version": 2}),
            "a stale head",
        );
        refused(
            json!({"to_version": 9, "expected_version": 3}),
            "a version that does not exist",
        );
        refused(
            json!({"to_version": 3, "expected_version": 3}),
            "the head itself",
        );
        assert_eq!(versions(&k, &records), before, "a refused rollback wrote");

        let out = tool_rollback_ontology(
            &k,
            &with(
                &admin(None),
                json!({"to_version": 1, "expected_version": 3, "rationale": "B and C were wrong"}),
            ),
        )
        .unwrap();
        assert_eq!(out["koid"], koid.as_str());
        assert_eq!(out["version"], 4, "{out}");
        assert_eq!(
            out["semantic_version"], "2.0.0",
            "removing B and C is major: {out}"
        );
        assert_eq!(classes_of(&k, &koid), vec!["A".to_string()]);
        let admin_s = crate::Subject::with_roles("admin", &["admin"]);
        let impact = k.get(admin_s.clone(), &ids(&out)).unwrap();
        assert_eq!(
            impact.properties.get("rolled_back_from"),
            Some(&Value::Int(1))
        );
        let decision = k
            .get(
                admin_s,
                &KOID::from_hex(out["decision"].as_str().unwrap()).unwrap(),
            )
            .unwrap();
        assert_eq!(
            decision.properties.get("kind"),
            Some(&Value::Text("rollback".into()))
        );
        assert_eq!(
            decision.properties.get("rationale"),
            Some(&Value::Text("B and C were wrong".into()))
        );
        let mut after = versions(&k, &records);
        after.retain(|v| !(v.0 == koid && v.2 == 4));
        assert_eq!(after, before, "a rollback changed history");
    }

    /// A rollback reaches only the caller's own tenant's ontology.
    #[test]
    fn a_rollback_stays_in_its_tenant() {
        use super::tool_rollback_ontology;
        let _serial = crate::http::ontology_serial();
        let k = kernel();
        let v1 = save(&k, Some("acme"), &["A"], None);
        let _v2 = save(&k, Some("acme"), &["A", "B"], v1["version"].as_u64());
        let e = tool_rollback_ontology(
            &k,
            &with(
                &admin(Some("globex")),
                json!({"to_version": 1, "expected_version": 2}),
            ),
        )
        .expect_err("globex has no ontology to roll back");
        assert!(!e.contains(v1["koid"].as_str().unwrap()), "{e}");
        assert_eq!(classes_of(&k, v1["koid"].as_str().unwrap()), vec!["A", "B"]);
    }
}
