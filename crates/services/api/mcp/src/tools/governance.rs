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
}
