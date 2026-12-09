//! Ontology governance in the server: what a change affects outside the ontology.

use crate::{Kernel, Subject};
use aikoql_kernel::knowledge::evolution::Change;
use aikoql_kernel::knowledge::governance::Dependent;

/// The saved views, reports, agents, programs, workflows, triggers and benchmarks `subject` can
/// read that use an element `changes` removed or changed, and whether the list was cut.
pub(crate) fn dependents(
    _k: &Kernel,
    _subject: &Subject,
    _changes: &[Change],
) -> Result<(Vec<Dependent>, bool), String> {
    Ok((vec![], false))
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
            "MATCH Order WHERE note = 'Customer' RETURN *",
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
}
