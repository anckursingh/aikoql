use super::*;
use crate::sources::import::metric_over_imported_rows::with_revenue;
use crate::sources::testkit::tmp_db;

fn admin(extra: J) -> J {
    let mut a = json!({"subject": "admin", "roles": ["admin"]});
    for (k, v) in extra.as_object().unwrap() {
        a[k] = v.clone();
    }
    a
}

fn db() -> String {
    tmp_db("metric-query").to_string_lossy().into_owned()
}

#[test]
fn answers_revenue_by_region_with_usage_and_provenance() {
    with_revenue(|k| {
        let out = tool_metric_query(
            k,
            &admin(json!({"metric": "revenue", "group_by": ["region"]})),
            &db(),
        )
        .unwrap();
        assert_eq!(out["outcome"], "answered", "{out}");
        assert_eq!(out["answerable"], true);
        assert_eq!(
            out["groups"],
            json!([
                {"key": {"region": "EU"}, "value": "100.25", "rows": 1},
                {"key": {"region": "IN"}, "value": "30.10", "rows": 1},
                {"key": {"region": null}, "value": "25.05", "rows": 2},
            ])
        );
        assert!(out["usage"]["rows_read"].as_u64().unwrap() >= 4, "{out}");
        let (ko, _) = crate::http::active_ontology_for(k, None).unwrap();
        assert_eq!(
            out["provenance"]["ontology"],
            json!({"koid": ko.koid.to_hex(), "version": ko.version})
        );
        assert_eq!(out["provenance"]["metrics"][0]["id"], "revenue");
        assert_eq!(
            out["provenance"]["metrics"][0]["digest"]
                .as_str()
                .unwrap()
                .len(),
            64
        );
        assert!(out["provenance"]["tz_database"].is_string(), "{out}");
    });
}

#[test]
fn a_filter_and_a_time_window_narrow_the_answer() {
    with_revenue(|k| {
        let out = tool_metric_query(
            k,
            &admin(json!({"metric": "revenue", "group_by": ["region"],
                          "filters": [{"dimension": "region", "op": "=", "value": "EU"}]})),
            &db(),
        )
        .unwrap();
        assert_eq!(
            out["groups"],
            json!([{"key": {"region": "EU"}, "value": "100.25", "rows": 1}]),
            "{out}"
        );
        let out = tool_metric_query(
            k,
            &admin(json!({"metric": "revenue",
                          "time": {"from": "2026-02-01", "to": "2026-03-01", "grain": "month"}})),
            &db(),
        )
        .unwrap();
        assert_eq!(
            out["groups"],
            json!([{"key": {"time": "2026-02-01"}, "value": "55.15", "rows": 3}]),
            "{out}"
        );
    });
}

#[test]
fn answerable_says_yes_without_reading_a_row() {
    with_revenue(|k| {
        let out = tool_metric_answerable(
            k,
            &admin(json!({"metric": "revenue", "group_by": ["region"]})),
            &db(),
        )
        .unwrap();
        assert_eq!(out["outcome"], "answerable", "{out}");
        assert_eq!(out["answerable"], true);
        assert_eq!(out["metric"], "revenue");
        assert_eq!(out["digest"].as_str().unwrap().len(), 64);
        assert!(
            out.get("groups").is_none() && out.get("usage").is_none(),
            "{out}"
        );
    });
}

#[test]
fn an_unanswerable_question_is_a_result_with_every_category() {
    with_revenue(|k| {
        for tool in [tool_metric_query, tool_metric_answerable] {
            let out = tool(k, &admin(json!({"metric": "profit"})), &db()).unwrap();
            assert_eq!(out["outcome"], "refused", "{out}");
            assert_eq!(out["answerable"], false);
            assert_eq!(out["code"], "unanswerable");
            // the ontology names no such thing at all
            assert_eq!(out["categories"], json!(["concept_absent"]), "{out}");
            assert!(out["findings"][0]["message"].is_string());

            let out = tool(
                k,
                &admin(json!({"metric": "revenue", "group_by": ["planet"]})),
                &db(),
            )
            .unwrap();
            assert_eq!(out["categories"], json!(["concept_absent"]), "{out}");
        }
    });
}

#[test]
fn a_lowered_limit_refuses_as_evidence_insufficient() {
    with_revenue(|k| {
        let out = tool_metric_query(
            k,
            &admin(json!({"metric": "revenue", "limits": {"max_rows_read": 1}})),
            &db(),
        )
        .unwrap();
        assert_eq!(out["outcome"], "refused", "{out}");
        assert_eq!(out["code"], "evidence_insufficient");
        assert_eq!(out["categories"], json!(["evidence_insufficient"]));
        // answerable reads nothing, so no budget refuses it
        let out = tool_metric_answerable(
            k,
            &admin(json!({"metric": "revenue", "limits": {"max_rows_read": 1}})),
            &db(),
        )
        .unwrap();
        assert_eq!(out["answerable"], true, "{out}");
    });
}

#[test]
fn a_question_never_raises_the_server_limits() {
    let server = Limits {
        max_rows_read: 10,
        ..Limits::default()
    };
    let (_, asked) = parse(&json!({"metric": "m", "limits": {"max_rows_read": 1000}})).unwrap();
    assert_eq!(server.lower(&asked).max_rows_read, 10);
    let (_, asked) = parse(&json!({"metric": "m"})).unwrap();
    assert_eq!(server.lower(&asked), server, "nothing asked lowers nothing");
    let (_, asked) = parse(&json!({"metric": "m", "limits": {"deadline_ms": 5}})).unwrap();
    assert_eq!(server.lower(&asked).deadline_ms, Some(5));
}

#[test]
fn a_question_may_not_name_the_index_entries_cap() {
    // a cap the caller could move would let it measure other tenants' data
    let r = parse(&json!({"metric": "m", "limits": {"max_index_entries": 1}}));
    assert!(r.is_err(), "the cap was accepted from a question");
    let (_, asked) = parse(&json!({"metric": "m"})).unwrap();
    assert_eq!(
        Limits::default().lower(&asked).max_index_entries,
        Limits::default().max_index_entries
    );
}

#[test]
fn a_scope_with_no_published_ontology_refuses_as_concept_absent() {
    with_revenue(|k| {
        let out = tool_metric_query(
            k,
            &json!({"subject": "ana", "roles": ["admin"], "tenant": "acme", "metric": "revenue"}),
            &db(),
        )
        .unwrap();
        assert_eq!(out["outcome"], "refused", "{out}");
        assert_eq!(out["categories"], json!(["concept_absent"]));
        // and a scoped caller is never shown the platform scope's answer
        assert!(out.get("groups").is_none());
    });
}

#[test]
fn malformed_arguments_are_invalid_argument() {
    let bad = [
        json!({}),
        json!({"metric": ""}),
        json!({"metric": 5}),
        json!({"metric": "m", "group_by": "region"}),
        json!({"metric": "m", "group_by": [1]}),
        json!({"metric": "m", "filters": {}}),
        json!({"metric": "m", "filters": [{"dimension": "d", "op": "like", "value": 1}]}),
        json!({"metric": "m", "filters": [{"dimension": "d", "op": "=", "value": 1, "x": 1}]}),
        json!({"metric": "m", "filters": [{"dimension": "", "op": "=", "value": 1}]}),
        json!({"metric": "m", "filters": [{"dimension": "d", "op": "="}]}),
        json!({"metric": "m", "filters": [{"dimension": "d", "op": "=", "value": [1]}]}),
        json!({"metric": "m", "filters": [{"dimension": "d", "op": "=",
                                           "value": {"date": "2026-01-01", "decimal": "1"}}]}),
        json!({"metric": "m", "filters": [{"dimension": "d", "op": "=", "value": {"month": "1"}}]}),
        json!({"metric": "m", "filters": [{"dimension": "d", "op": "eq", "value": 1}]}),
        json!({"metric": "m", "filters": [{"dimension": "d", "op": "=", "value": 1e-7}]}),
        json!({"metric": "m", "filters": [{"dimension": "d", "op": "=", "value": 1e300}]}),
        json!({"metric": "m", "time": "2026"}),
        json!({"metric": "m", "time": {"from": "2026-01-01", "zone": "UTC"}}),
        json!({"metric": "m", "time": {"from": 2026}}),
        json!({"metric": "m", "limits": {"max_rows_read": 0}}),
        json!({"metric": "m", "limits": {"max_bytes": -1}}),
        json!({"metric": "m", "limits": {"max_groups": 1.5}}),
        json!({"metric": "m", "limits": {"rows": 5}}),
        json!({"metric": "m", "tenant": ""}),
    ];
    let k = crate::sources::testkit::kernel();
    for args in bad {
        let e = tool_metric_query(&k, &args, &db()).expect_err(&args.to_string());
        assert!(e.starts_with(INVALID_ARGUMENT), "{args}: {e}");
    }
    // a key that is not plain text is not echoed back
    let e = tool_metric_query(
        &k,
        &json!({"metric": "m", "time": {"<img src=x>": 1}}),
        &db(),
    )
    .unwrap_err();
    assert!(!e.contains("<img"), "{e}");
}

#[test]
fn typed_filter_values_reach_the_question() {
    let (q, _) = parse(&json!({"metric": "m", "filters": [
        {"dimension": "a", "op": ">=", "value": {"date": "2026-01-01"}},
        {"dimension": "b", "op": "<", "value": {"timestamp": "2026-01-01T00:00:00Z"}},
        {"dimension": "c", "op": "!=", "value": {"decimal": "10.50"}},
        {"dimension": "d", "op": "=", "value": 2.5},
        {"dimension": "e", "op": "=", "value": 7},
        {"dimension": "f", "op": "=", "value": true},
        {"dimension": "g", "op": "=", "value": null},
    ]}))
    .unwrap();
    let got: Vec<(FilterOp, Literal)> = q.filters.into_iter().map(|f| (f.op, f.value)).collect();
    assert_eq!(
        got,
        vec![
            (FilterOp::Ge, Literal::Date("2026-01-01".into())),
            (
                FilterOp::Lt,
                Literal::Timestamp("2026-01-01T00:00:00Z".into())
            ),
            (FilterOp::Ne, Literal::Decimal("10.50".into())),
            (FilterOp::Eq, Literal::Decimal("2.5".into())),
            (FilterOp::Eq, Literal::Int(7)),
            (FilterOp::Eq, Literal::Bool(true)),
            (FilterOp::Eq, Literal::Null),
        ]
    );
}

#[test]
fn each_query_writes_one_audit_line_naming_no_value() {
    with_revenue(|k| {
        let db = db();
        tool_metric_query(
            k,
            &admin(json!({"metric": "revenue",
                          "filters": [{"dimension": "region", "op": "=", "value": "EU-SECRET"}]})),
            &db,
        )
        .unwrap();
        let log = std::fs::read_to_string(crate::audit::audit_log_path(&db)).unwrap();
        let lines: Vec<J> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{log}");
        assert_eq!(lines[0]["tool"], "metric_question");
        assert_eq!(lines[0]["agent"], "admin");
        assert_eq!(lines[0]["outcome"], "answered");
        let detail = lines[0]["detail"].as_str().unwrap();
        assert!(detail.starts_with("metric_query "), "{detail}");
        assert!(detail.contains("metric=revenue"), "{detail}");
        assert!(!log.contains("EU-SECRET"), "{log}");
    });
}

/// Over MCP the dispatcher writes its tool-call line as for every tool; the question adds one
/// event line. Neither names a filter value.
#[test]
fn over_mcp_a_question_adds_one_event_line_and_no_value() {
    with_revenue(|k| {
        let db = db();
        let txns: crate::tools::txn::TxnRegistry = Default::default();
        let mut session = crate::session::McpSession::default();
        let args = admin(json!({"metric": "revenue",
            "filters": [{"dimension": "region", "op": "=", "value": "EU-SECRET"}]}));
        crate::tool_registry::call_tool(k, "metric_query", &args, &db, &mut session, None, &txns)
            .unwrap();
        let log = std::fs::read_to_string(crate::audit::audit_log_path(&db)).unwrap();
        let tools: Vec<String> = log
            .lines()
            .map(|l| serde_json::from_str::<J>(l).unwrap()["tool"].to_string())
            .collect();
        assert_eq!(tools, ["\"metric_question\"", "\"metric_query\""], "{log}");
        assert!(!log.contains("EU-SECRET"), "{log}");
    });
}

#[test]
fn the_server_limits_bound_a_question_that_asks_for_none() {
    with_revenue(|k| {
        let server = Limits {
            max_rows_read: 1,
            ..Limits::default()
        };
        let out = ask(
            k,
            &admin(json!({"metric": "revenue"})),
            &db(),
            true,
            &server,
        )
        .unwrap();
        assert_eq!(out["code"], "evidence_insufficient", "{out}");
        // and asking for more does not lift them
        let out = ask(
            k,
            &admin(json!({"metric": "revenue", "limits": {"max_rows_read": 1000000}})),
            &db(),
            true,
            &server,
        )
        .unwrap();
        assert_eq!(out["code"], "evidence_insufficient", "{out}");
    });
}

#[test]
fn a_name_the_caller_sent_is_never_echoed_when_it_is_not_plain() {
    with_revenue(|k| {
        for args in [
            json!({"metric": "<img src=x>"}),
            json!({"metric": "revenue", "group_by": ["<b>x</b>"]}),
            json!({"metric": "revenue",
                   "filters": [{"dimension": "<i>d</i>", "op": "=", "value": 1}]}),
        ] {
            let out = tool_metric_query(k, &admin(args.clone()), &db()).unwrap();
            let text = out.to_string();
            assert!(!text.contains('<'), "{args}: {text}");
        }
    });
}

#[test]
fn an_alias_names_the_metric() {
    with_revenue(|k| {
        let out = tool_metric_answerable(k, &admin(json!({"metric": "income"})), &db()).unwrap();
        assert_eq!(out["metric"], "revenue", "{out}");
    });
}

#[test]
fn outcomes_are_counted() {
    let count = |o: &str| {
        let text = crate::observability::prometheus_metric_query_metrics();
        let line = format!("aikoql_metric_queries_total{{outcome=\"{o}\"}} ");
        text.lines()
            .find_map(|l| l.strip_prefix(line.as_str()))
            .unwrap_or_else(|| panic!("{o} not rendered: {text}"))
            .parse::<u64>()
            .unwrap()
    };
    for o in ["answered", "answerable", "refused", "unsupported", "failed"] {
        count(o);
    }
    with_revenue(|k| {
        let before = count("refused");
        tool_metric_query(k, &admin(json!({"metric": "profit"})), &db()).unwrap();
        assert!(count("refused") > before);
    });
}

#[test]
fn both_tools_are_registered_read_only_tools() {
    for tool in ["metric_query", "metric_answerable"] {
        // a declared schema refuses an argument it does not list, without repeating the name
        // (the name is the caller's text); the reply lists the arguments the tool takes
        let e = crate::tool_registry::validate_args(tool, &json!({"metric": "m", "bogus": 1}))
            .expect_err(tool);
        assert!(e.contains("an argument it does not declare"), "{e}");
        assert!(
            !e.contains("bogus"),
            "the caller's argument is never echoed: {e}"
        );
        crate::tool_registry::validate_args(
            tool,
            &json!({"metric": "m", "group_by": [], "filters": [], "time": {}, "limits": {}}),
        )
        .unwrap();
        // a read-scoped token reaches it
        let read = vec![crate::authz::READ_SCOPE_ROLE.to_string()];
        assert!(
            crate::authz::check_scope(&read, tool, &json!({})).is_ok(),
            "{tool}"
        );
    }
}

#[test]
fn each_failure_has_its_outcome_and_a_message_that_names_no_stored_value() {
    use aikoql_kernel::knowledge::metric_eval::EvalError;
    let out = failure(&ExecError::Unsupported("a derived semi-additive metric"));
    assert_eq!(out["outcome"], "unsupported");
    assert_eq!(out["code"], "unsupported");
    assert_eq!(out["message"], "a derived semi-additive metric");
    let out = failure(&ExecError::SemiAdditiveTie {
        at: "Balance.as_of".into(),
    });
    assert_eq!(
        (out["outcome"].as_str(), out["code"].as_str()),
        (Some("failed"), Some("semi_additive_tie"))
    );
    assert!(out["message"].as_str().unwrap().contains("Balance.as_of"));
    let out = failure(&ExecError::Eval(EvalError::Overflow));
    assert_eq!(out["code"], "overflow");
    // the kernel's own text may name what the caller does not see: it never leaves
    let out = failure(&ExecError::Kernel(aikoql_kernel::KError::InvalidQuery(
        "SECRET-ROW-VALUE".into(),
    )));
    assert_eq!(out["code"], "internal");
    assert!(!out.to_string().contains("SECRET"), "{out}");
    // the server's cap on index entries examined names no count and no tenant
    let out = failure(&ExecError::IndexEntries);
    assert_eq!(
        (out["outcome"].as_str(), out["code"].as_str()),
        (Some("failed"), Some("scan_limit"))
    );
    assert_eq!(
        out["message"],
        "the question would examine more stored objects than this server allows"
    );
    // a budget is a refusal with its category
    let out = failure(&ExecError::Groups { limit: 1 });
    assert_eq!(out["outcome"], "refused");
    assert_eq!(out["categories"], json!(["evidence_insufficient"]));
}

#[test]
fn a_value_keeps_its_kind_and_a_decimal_stays_exact() {
    assert_eq!(value(&MetricValue::Int(7)), json!(7));
    assert_eq!(value(&MetricValue::Float(2.5)), json!(2.5));
    assert_eq!(value(&MetricValue::Bool(true)), json!(true));
    assert_eq!(value(&MetricValue::Null), J::Null);
    let d = aikoql_kernel::knowledge::decimal::Decimal::parse("10.50").unwrap();
    assert_eq!(value(&MetricValue::Decimal(d)), json!("10.50"));
}

/// C9 adversarial: a huge question costs bounded work and gets a bounded reply. Lists past a
/// small cap are refused as malformed before any planning; a long name is refused by length;
/// neither is echoed.
#[test]
fn a_huge_question_gets_a_small_reply_and_no_echo() {
    with_revenue(|k| {
        let big = "<b>".repeat(350_000); // about 1 MiB
        let many = |item: J, n: usize| J::Array(vec![item; n]);
        let filter = json!({"dimension": "region", "op": "=", "value": "EU"});
        let cases = [
            json!({"metric": big.clone()}),
            json!({"metric": "revenue", "group_by": many(json!("x"), 100_000)}),
            json!({"metric": "revenue",
                   "group_by": (0..100_000).map(|i| format!("x{i}")).collect::<Vec<_>>()}),
            json!({"metric": "revenue", "filters": (0..100_000)
                .map(|i| json!({"dimension": format!("d{i}"), "op": "=", "value": 1}))
                .collect::<Vec<_>>()}),
            json!({"metric": "revenue", "group_by": many(json!("region"), 10_000)}),
            json!({"metric": "revenue", "group_by": [big.clone()]}),
            json!({"metric": "revenue", "filters": many(filter, 100_000)}),
            json!({"metric": "revenue",
                   "filters": [{"dimension": "region", "op": "=", "value": big.clone()}]}),
            json!({"metric": "revenue", "time": {"from": big.clone()}}),
        ];
        for args in cases {
            let started = std::time::Instant::now();
            let reply = match tool_metric_query(k, &admin(args.clone()), &db()) {
                Ok(out) => out.to_string(),
                Err(e) => e,
            };
            let what = &args.to_string()[..80];
            assert!(
                reply.len() < 4096,
                "{what}: a reply of {} bytes",
                reply.len()
            );
            assert!(!reply.contains("<b>"), "{what}: echoes the input");
            assert!(
                started.elapsed().as_secs() < 5,
                "{what}: took {:?}",
                started.elapsed()
            );
        }
    });
}

/// Merged with #75: through the dispatcher, a network caller naming another tenant than its
/// token's is refused before the question runs; naming none asks in its own tenant, which has no
/// ontology here, so the unscoped store's revenue is never answered to it.
#[test]
fn a_network_caller_asks_only_in_its_own_tenant() {
    use std::sync::{Arc, Mutex};
    with_revenue(|k| {
        let db = Arc::new(db());
        let txns: crate::tools::txn::TxnRegistry = Default::default();
        let limiter = Mutex::new(crate::rate_limiter::RateLimiter::new(false, 0));
        let mut session = crate::session::McpSession {
            trust_mode: crate::session::TrustMode::Tcp,
            agent_id: "tcp-agent".into(),
            tenant: Some("acme".into()),
            roles: vec!["viewer".into()],
            ..Default::default()
        };
        for tool in ["metric_query", "metric_answerable"] {
            let mut ask = |args: J| -> String {
                let out = Arc::new(Mutex::new(Vec::<u8>::new()));
                let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                 "params": {"name": tool, "arguments": args}});
                crate::dispatcher::handle_message(
                    k,
                    &mut Default::default(),
                    &out,
                    &limiter,
                    &db,
                    &mut session,
                    msg,
                    None,
                    30,
                    &txns,
                );
                let bytes = out.lock().unwrap().clone();
                String::from_utf8(bytes).unwrap()
            };
            let refused = ask(json!({"metric": "revenue", "tenant": "other"}));
            assert!(refused.contains("ACCESS_DENIED"), "{tool}: {refused}");
            let own = ask(json!({"metric": "revenue"}));
            assert!(own.contains("concept_absent"), "{tool}: {own}");
            assert!(!own.contains("100.25"), "{tool}: {own}");
        }
    });
}

/// The governed types the ontology lookup reads the indexes of: the global `type/<name>/` or a
/// tenant's `ttype/<tag><name>` (`repository.rs`).
const GOVERNED: [&str; 2] = ["aikoql:active-ontology", "Ontology"];

/// A memory engine that can fail reads of one governed index and counts how they are read.
#[derive(Default)]
struct Probe {
    inner: aikoql_kernel::MemoryEngine,
    /// Index into [`GOVERNED`] of the index whose reads fail, plus one; 0 for none.
    fail: std::sync::atomic::AtomicUsize,
    whole: std::sync::atomic::AtomicUsize,
    widest: std::sync::atomic::AtomicUsize,
}

impl Probe {
    fn governed(&self, prefix: &[u8]) -> aikoql_kernel::KResult<bool> {
        use std::sync::atomic::Ordering::SeqCst;
        let hit = GOVERNED.iter().position(|g| {
            prefix.starts_with(format!("type/{g}/").as_bytes())
                || (prefix.starts_with(b"ttype/") && prefix.ends_with(g.as_bytes()))
        });
        if hit.is_some_and(|i| self.fail.load(SeqCst) == i + 1) {
            return Err(aikoql_kernel::KError::Store("injected read failure".into()));
        }
        Ok(hit.is_some())
    }
}

impl aikoql_kernel::StorageEngine for Probe {
    fn get(&self, key: &[u8]) -> aikoql_kernel::KResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn scan(&self, prefix: &[u8]) -> aikoql_kernel::KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.governed(prefix)? {
            self.whole.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.scan(prefix)
    }
    fn scan_from(
        &self,
        prefix: &[u8],
        start: &[u8],
    ) -> aikoql_kernel::KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.governed(prefix)? {
            self.whole.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.scan_from(prefix, start)
    }
    fn predecessor(
        &self,
        prefix: &[u8],
        at: &[u8],
    ) -> aikoql_kernel::KResult<Option<(Vec<u8>, Vec<u8>)>> {
        self.inner.predecessor(prefix, at)
    }
    fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> aikoql_kernel::KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.governed(prefix)? {
            self.widest
                .fetch_max(limit, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.scan_page(prefix, after, limit)
    }
    fn write_batch(&self, batch: &aikoql_kernel::WriteBatch) -> aikoql_kernel::KResult<()> {
        self.inner.write_batch(batch)
    }
}

fn probed() -> (std::sync::Arc<Probe>, std::sync::Arc<Kernel>) {
    let probe = std::sync::Arc::new(Probe::default());
    let k = Kernel::open(
        probe.clone(),
        std::sync::Arc::new(aikoql_kernel::ManualClock::new(10_000)),
        0xBEEF,
    )
    .unwrap();
    (probe, std::sync::Arc::new(k))
}

/// A failed read of either governed index is a failure with a stable code, never "this scope has
/// no published ontology".
#[test]
fn a_failed_ontology_lookup_is_a_failure_never_concept_absent() {
    for which in 1..=GOVERNED.len() {
        let (probe, k) = probed();
        crate::sources::import::metric_over_imported_rows::with_revenue_on(k, |k| {
            probe.fail.store(which, std::sync::atomic::Ordering::SeqCst);
            let out = tool_metric_query(k, &admin(json!({"metric": "revenue"})), &db()).unwrap();
            assert_eq!(out["outcome"], "failed", "index {which}: {out}");
            assert_eq!(out["code"], "internal", "index {which}: {out}");
            assert!(!out.to_string().contains("injected"), "{out}");
        });
    }
}

/// `publications` ontologies published in another tenant.
fn crowd(k: &Kernel, publications: usize) {
    use aikoql_kernel::knowledge::governance::{DecisionInput, Publication};
    let (ko, _) = crate::http::active_ontology_for(k, None).unwrap();
    let base = OntologyDef::from_ko(&ko).unwrap();
    for i in 0..publications {
        let mut def = base.clone();
        def.namespace = format!("crowd{i}");
        k.publish_ontology(Publication {
            context: aikoql_kernel::KnowledgeContext::new(aikoql_kernel::Subject::with_roles(
                "globex-admin",
                &["admin"],
            )),
            koid: None,
            expected_version: 0,
            metadata: aikoql_kernel::Metadata {
                type_name: aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE.into(),
                tenant: Some("globex".into()),
                schema_version: 1,
                tags: vec![],
            },
            properties: def.to_property_map(),
            security: None,
            note: None,
            decision: DecisionInput {
                kind: "publish".into(),
                policy: "direct".into(),
                policy_version: 1,
                rationale: Some("crowd".into()),
                evidence: vec![],
                evidence_versions: Default::default(),
                expected_policy_generation: None,
                proposal: None,
            },
            dependents: vec![],
            dependents_truncated: false,
            rolled_back_from: None,
            idempotency_key: None,
        })
        .expect("published");
    }
}

/// The ontology lookup reads only the caller's governed index entries, a page at a time, under
/// the cap the rows' walk shares: another tenant's publications never move the outcome or the
/// least cap that answers, and are never read.
#[test]
fn another_tenant_s_publications_never_move_the_ontology_lookup() {
    let least = |publications: usize| {
        let (probe, k) = probed();
        let mut found = 0;
        crate::sources::import::metric_over_imported_rows::with_revenue_on(k, |k| {
            crowd(k, publications);
            use std::sync::atomic::Ordering::SeqCst;
            probe.whole.store(0, SeqCst);
            let q = admin(json!({"metric": "revenue"}));
            let out = ask(k, &q, &db(), true, &Limits::default()).unwrap();
            assert_eq!(out["outcome"], "answered", "{out}");
            assert_eq!(
                probe.whole.load(SeqCst),
                0,
                "a governed index was read whole"
            );
            assert!(probe.widest.load(SeqCst) <= 256, "a page past 256 entries");
            let at = |cap: usize| {
                let server = Limits {
                    max_index_entries: cap,
                    ..Limits::default()
                };
                let out = ask(k, &q, &db(), true, &server).unwrap();
                if out["outcome"] != "answered" {
                    assert_eq!(out["code"], "scan_limit", "{out}");
                    assert!(!out.to_string().contains("globex"), "{out}");
                }
                out["outcome"] == "answered"
            };
            found = (1..500).find(|c| at(*c)).expect("answers");
            assert!(!at(found - 1));
        });
        found
    };
    assert_eq!(
        least(0),
        least(40),
        "another tenant's publications moved the cap"
    );
}
