//! Opt-in deterministic retrieval over the native lookup, similarity and edge APIs.
use crate::helpers::{current_vector_model, parse_vector};
use crate::session::subject_of;
use crate::{json, Direction, Fusion, KError, Kernel, SimilarityQuery, Value, J, KOID};
use aikoql_kernel::routing::{
    decide, exact_ids, refine_after_hybrid, AliasIndex, QueryHint, Route, RouteMode,
    MAX_ROUTE_SEEDS,
};
use aikoql_kernel::{KnowledgeObject, LifecycleState, PropertyFilter, Subject};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

fn string_arg<'a>(args: &'a J, key: &str) -> Result<Option<&'a str>, String> {
    args.get(key)
        .map(|v| {
            v.as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("invalid {key}"))
        })
        .transpose()
}

fn visible(k: &Kernel, subject: &Subject, id: KOID) -> Result<Option<KnowledgeObject>, String> {
    match k.get(subject.clone(), &id) {
        Ok(ko) if ko.lifecycle.state != LifecycleState::Deleted && ko.valid_at(k.clock_now()) => {
            Ok(Some(ko))
        }
        Ok(_) | Err(KError::NotFound(_)) | Err(KError::AccessDenied { .. }) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn seed_ids(args: &J) -> Result<Vec<KOID>, String> {
    let Some(value) = args.get("linked_entities") else {
        return Ok(Vec::new());
    };
    let values = value
        .as_array()
        .filter(|v| v.len() <= MAX_ROUTE_SEEDS)
        .ok_or("invalid linked_entities; expected at most 16 KOIDs")?;
    values
        .iter()
        .map(|value| {
            let text = value
                .as_str()
                .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or("invalid linked entity KOID")?;
            KOID::from_hex(text).map_err(|_| "invalid linked entity KOID".into())
        })
        .collect()
}

fn aliases(ko: &KnowledgeObject) -> impl Iterator<Item = &str> {
    let names = ["name", "title", "label", "id"]
        .into_iter()
        .filter_map(|key| match ko.properties.get(key) {
            Some(Value::Text(s)) => Some(s.as_str()),
            _ => None,
        });
    let alternative = match ko.properties.get("aliases") {
        Some(Value::List(list)) => list.as_slice(),
        _ => &[],
    };
    names.chain(alternative.iter().take(60).filter_map(|value| match value {
        Value::Text(s) => Some(s.as_str()),
        _ => None,
    }))
}

fn resolve(
    k: &Kernel,
    subject: &Subject,
    args: &J,
    text: &str,
    mode: RouteMode,
) -> Result<(Vec<KOID>, Vec<KOID>), String> {
    let exact = exact_ids(text);
    let supplied = seed_ids(args)?;
    let all: BTreeSet<_> = exact.iter().chain(&supplied).copied().collect();
    if all.len() > MAX_ROUTE_SEEDS {
        return Err("too many route seeds".into());
    }
    let mut objects = Vec::new();
    for id in all {
        if let Some(ko) = visible(k, subject, id)? {
            objects.push(ko);
        }
    }
    let resolved_exact = exact
        .into_iter()
        .filter(|id| objects.iter().any(|ko| &ko.koid == id))
        .collect();
    let linked = if mode == RouteMode::Auto {
        AliasIndex::new(
            objects
                .iter()
                .flat_map(|ko| aliases(ko).map(move |label| (ko.koid, label))),
        )?
        .resolve(text)
    } else {
        objects
            .iter()
            .map(|ko| ko.koid)
            .filter(|id| supplied.contains(id))
            .collect()
    };
    Ok((resolved_exact, linked))
}

fn row(ko: &KnowledgeObject, score: f32, lag: u64) -> J {
    json!({"koid":ko.koid.to_hex(),"score":score,"index_lag_ms":lag,"type_name":ko.metadata.type_name,"version":ko.version})
}

fn graph(
    k: &Kernel,
    subject: &Subject,
    seeds: &[KOID],
    relation: Option<&str>,
    direction: Option<Direction>,
    type_name: Option<&str>,
    cap: usize,
    exclude: &BTreeSet<KOID>,
) -> Result<Vec<J>, String> {
    let mut results = Vec::new();
    let mut seen = exclude.clone();
    for seed in seeds {
        if visible(k, subject, *seed)?.is_none() {
            continue;
        }
        for dir in [Direction::Outbound, Direction::Inbound] {
            if direction.is_some_and(|want| want != dir) {
                continue;
            }
            // The existing authorized adjacency API loads the one-hop edges.
            let mut edges = match k.readable_edges(subject, seed, relation, dir) {
                Ok(edges) => edges,
                Err(KError::NotFound(_)) | Err(KError::AccessDenied { .. }) => continue,
                Err(error) => return Err(error.to_string()),
            };
            edges.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
            for (rel, id) in edges {
                if id == *seed || seen.contains(&id) {
                    continue;
                }
                let Some(ko) = visible(k, subject, id)? else {
                    continue;
                };
                if type_name.is_some_and(|name| ko.metadata.type_name != name) {
                    continue;
                }
                seen.insert(id);
                let mut hit = row(&ko, 1.0, 0);
                hit["graph"] = json!({"seed_id":seed.to_hex(),"relation":rel,"direction":if dir == Direction::Outbound {"outbound"} else {"inbound"},"depth":1});
                results.push(hit);
                if results.len() == cap {
                    return Ok(results);
                }
            }
        }
    }
    Ok(results)
}

fn graph_backed_hits(
    k: &Kernel,
    subject: &Subject,
    rows: &[J],
    relation: Option<&str>,
    direction: Option<Direction>,
) -> Result<Vec<KOID>, String> {
    let mut seeds = Vec::new();
    for row in rows.iter().take(3) {
        let id = row
            .get("koid")
            .and_then(J::as_str)
            .ok_or("missing routed result identity")?;
        let id = KOID::from_hex(id).map_err(|e| e.to_string())?;
        if visible(k, subject, id)?.is_none() {
            continue;
        }
        for dir in [Direction::Outbound, Direction::Inbound] {
            if direction.is_some_and(|want| want != dir) {
                continue;
            }
            match k.readable_edges(subject, &id, relation, dir) {
                Ok(edges) if !edges.is_empty() => {
                    seeds.push(id);
                    break;
                }
                Ok(_) | Err(KError::NotFound(_)) | Err(KError::AccessDenied { .. }) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    Ok(seeds)
}

struct SimilarityResult {
    rows: Vec<J>,
    embedded: bool,
    dense: bool,
    fallback: Option<&'static str>,
}

fn similarity(
    k: &Kernel,
    args: &J,
    subject: &Subject,
    text: &str,
    vector_only: bool,
    allow_text_fallback: bool,
    cap: usize,
    type_name: Option<&str>,
) -> Result<SimilarityResult, String> {
    if let Some(ms) = args.get("wait_for_freshness_ms").and_then(J::as_u64) {
        crate::tools::query::wait_fresh(k, ms);
    }
    let mut vector = parse_vector(args)?;
    let embedding_model = string_arg(args, "embedding_model")?.map(str::to_owned);
    let mut embedded = false;
    let mut model = embedding_model.clone();
    if vector.is_none() && !text.trim().is_empty() {
        match k.embed_text(text, embedding_model.as_deref()) {
            Ok(v) => {
                vector = Some(v);
                embedded = true;
                if model.is_none() {
                    model = current_vector_model();
                }
            }
            Err(KError::UnsupportedOperation(_)) => {}
            Err(e) => return Err(crate::helpers::scrub_urls(&e.to_string())),
        }
    }
    let dense = vector.is_some();
    if vector_only && !dense && !allow_text_fallback {
        return Err("vector route requires a vector or an available embedding model".into());
    }
    let mut fallback = (vector_only && !dense).then_some("embedding_unavailable");
    let vector_only = vector_only && dense;
    let query = SimilarityQuery {
        context: subject.clone().into(),
        filter: type_name.map(|t| PropertyFilter {
            type_name: Some(t.into()),
            required: Vec::new(),
        }),
        text: (!vector_only && !text.is_empty()).then(|| text.to_owned()),
        vector,
        embedding_model: model,
        k: cap,
        fusion: if vector_only {
            Fusion::VectorOnly
        } else {
            Fusion::Rrf { k0: 60 }
        },
    };
    let mut hits = k.find_similar(query.clone()).map_err(|e| e.to_string())?;
    if hits.is_empty() && vector_only && allow_text_fallback && !text.is_empty() {
        let hybrid = SimilarityQuery {
            text: Some(text.to_owned()),
            fusion: Fusion::Rrf { k0: 60 },
            ..query
        };
        hits = k.find_similar(hybrid).map_err(|e| e.to_string())?;
        fallback = Some("no_dense_results");
    }
    Ok(SimilarityResult {
        rows: hits
            .iter()
            .map(|h| row(&h.ko, h.score, h.index_lag_ms))
            .collect(),
        embedded,
        dense,
        fallback,
    })
}

fn fuse(text: Vec<J>, graph: Vec<J>, limit: usize) -> Result<Vec<J>, String> {
    let mut rows = BTreeMap::new();
    let mut lists = Vec::new();
    for list in [text, graph] {
        let mut keys = Vec::new();
        for hit in list {
            let key = hit["koid"]
                .as_str()
                .ok_or("missing routed result identity")?
                .to_owned();
            keys.push(key.clone());
            rows.entry(key)
                .and_modify(|previous: &mut J| {
                    if let Some(edge) = hit.get("graph") {
                        previous["graph"] = edge.clone();
                    }
                })
                .or_insert(hit);
        }
        lists.push(keys);
    }
    crate::tools::query::rrf_fuse(&lists)
        .into_iter()
        .take(limit)
        .map(|(key, score)| {
            let mut row = rows.remove(&key).ok_or("missing fused result")?;
            row["score"] = json!(score);
            Ok(row)
        })
        .collect()
}

pub(crate) fn find(k: &Kernel, args: &J) -> Result<J, String> {
    let started = Instant::now();
    let mode: RouteMode = match args.get("route") {
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| {
            "invalid route; expected auto, exact, vector, hybrid, graph, hybrid_plus_graph"
        })?,
        None => RouteMode::Auto,
    };
    let text = args
        .get("text")
        .map(|value| value.as_str().ok_or("invalid text"))
        .transpose()?
        .unwrap_or("");
    if text.len() > 16384 {
        return Err("query exceeds routing text limit".into());
    }
    let subject = subject_of(args);
    let type_name = string_arg(args, "type_name")?;
    let relation = string_arg(args, "rel_type")?;
    let direction = match string_arg(args, "direction")? {
        Some("inbound") => Some(Direction::Inbound),
        Some("outbound") => Some(Direction::Outbound),
        None => None,
        _ => return Err("invalid route direction".into()),
    };
    let cap = match args.get("k") {
        // Omitted route keeps the established default request size.
        None if args.get("route").is_none() => 5,
        None => 10,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=100).contains(n))
            .ok_or("route k must be 1..100")? as usize,
    };
    if let Some(hops) = args.get("max_hops") {
        if hops.as_u64() != Some(1) {
            return Err("routed graph traversal supports max_hops=1".into());
        }
    }
    let (exact, linked) = if matches!(mode, RouteMode::Hybrid | RouteMode::Vector) {
        (Vec::new(), Vec::new())
    } else {
        resolve(k, &subject, args, text, mode)?
    };
    let hint = QueryHint {
        raw_query: text,
        requested: mode,
        exact_ids: &exact,
        linked_entities: &linked,
        relation,
    };
    let mut route = decide(&hint);
    let initial_selected = route.name();
    if matches!(
        mode,
        RouteMode::Exact | RouteMode::Graph | RouteMode::HybridPlusGraph
    ) && route == Route::Hybrid
    {
        return Err("requested route requires available unambiguous seeds".into());
    }
    let route_started = Instant::now();
    let mut effective = route.name();
    let mut fallback = None;
    let mut embedded = false;
    let mut dense = false;
    let mut graph_candidates = 0;
    let mut similarity_candidates = 0;
    let mut graph_ms = 0.0;
    let mut similarity_ms = 0.0;
    let mut post_hybrid_ms = 0.0;
    let mut graph_context = Vec::new();
    let mut results = match &route {
        Route::Exact { seed } => visible(k, &subject, *seed)?
            .filter(|ko| type_name.is_none_or(|t| ko.metadata.type_name == t))
            .map(|ko| vec![row(&ko, 1.0, 0)])
            .unwrap_or_default(),
        Route::GraphOnly { seed_ids, .. } | Route::HybridPlusGraph { seed_ids, .. } => {
            let start = Instant::now();
            let hits = graph(
                k,
                &subject,
                seed_ids,
                relation,
                direction,
                type_name,
                cap,
                &BTreeSet::new(),
            )?;
            graph_ms = start.elapsed().as_secs_f64() * 1000.0;
            graph_candidates = hits.len();
            hits
        }
        _ => Vec::new(),
    };
    let needs_similarity = matches!(
        route,
        Route::Hybrid | Route::HybridPlusGraph { .. } | Route::VectorOnly
    ) || (mode == RouteMode::Auto && results.is_empty());
    if needs_similarity {
        if matches!(route, Route::Exact { .. } | Route::GraphOnly { .. }) {
            effective = "hybrid";
            fallback = Some("no_readable_route_results");
        }
        let start = Instant::now();
        let vector_route = route == Route::VectorOnly;
        let result = similarity(
            k,
            args,
            &subject,
            text,
            vector_route,
            mode == RouteMode::Auto,
            cap,
            type_name,
        )?;
        if let Some(reason) = result.fallback {
            effective = "hybrid";
            fallback = Some(reason);
        }
        let similar = result.rows;
        similarity_ms = start.elapsed().as_secs_f64() * 1000.0;
        embedded = result.embedded;
        dense = result.dense;
        similarity_candidates = similar.len();
        results = if matches!(route, Route::HybridPlusGraph { .. }) && !results.is_empty() {
            fuse(similar, results, cap)?
        } else {
            similar
        };
        if matches!(route, Route::HybridPlusGraph { .. }) && graph_candidates == 0 {
            effective = "hybrid";
            fallback = Some("no_readable_graph_results");
        }
        if mode == RouteMode::Auto && initial_selected == "hybrid" {
            let start = Instant::now();
            let top = graph_backed_hits(k, &subject, &results, relation, direction)?;
            route = refine_after_hybrid(&hint, &top);
            post_hybrid_ms = start.elapsed().as_secs_f64() * 1000.0;
            if let Route::HybridPlusGraph { seed_ids, .. } = &route {
                let excluded = results
                    .iter()
                    .map(|row| {
                        let id = row["koid"]
                            .as_str()
                            .ok_or("missing routed result identity")?;
                        KOID::from_hex(id).map_err(|error| error.to_string())
                    })
                    .collect::<Result<BTreeSet<_>, String>>()?;
                let start = Instant::now();
                graph_context = graph(
                    k, &subject, seed_ids, relation, direction, type_name, cap, &excluded,
                )?;
                graph_ms = start.elapsed().as_secs_f64() * 1000.0;
                graph_candidates = graph_context.len();
                if graph_context.is_empty() {
                    effective = "hybrid";
                    fallback = Some("no_readable_graph_results");
                } else {
                    effective = "hybrid_plus_graph";
                }
            }
        }
    }
    let reason = if mode != RouteMode::Auto {
        "explicit_override"
    } else {
        match &route {
            Route::Exact { .. } => "verified_exact_identity",
            Route::VectorOnly => "explicit_vector_intent",
            Route::GraphOnly { .. } => "single_identity_and_structural_intent",
            Route::HybridPlusGraph { .. } => "post_hybrid_entity_or_relational_intent",
            _ => "no_verified_specialized_intent",
        }
    };
    Ok(
        json!({"results":results,"graph_context":graph_context,"routing":{"requested":mode,"initial_selected":initial_selected,"selected":route.name(),"effective":effective,"reason":reason,"fallback":fallback,"embedding_generated":embedded,"dense_retrieval":dense,"graph_candidates":graph_candidates,"similarity_candidates":similarity_candidates,"resolution_ms":route_started.duration_since(started).as_secs_f64()*1000.0,"graph_ms":graph_ms,"post_hybrid_ms":post_hybrid_ms,"similarity_ms":similarity_ms,"total_ms":started.elapsed().as_secs_f64()*1000.0}}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use aikoql_graph::{GraphEngineApi, RelateRequest};
    use aikoql_kernel::{ManualClock, MemoryEngine, Metadata, RememberRequest};
    use std::sync::Arc;

    fn fixture(k: &Kernel, owner: &Subject, name: &str, ty: &str) -> KOID {
        let mut req = RememberRequest::create(
            owner.clone(),
            Metadata {
                type_name: ty.into(),
                tenant: owner.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("name".into(), Value::Text(name.into()));
        k.remember(req).unwrap().koid
    }

    #[test]
    fn routed_find_similar_uses_exact_and_graph_without_embedding() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10000)),
            21,
        )
        .unwrap();
        let owner = Subject::new("alice");
        let seed = fixture(&k, &owner, "Invoice ZX", "note");
        let target = fixture(&k, &owner, "Approved payment", "note");
        k.relate(RelateRequest::new(
            owner.clone(),
            seed,
            target,
            "references",
        ))
        .unwrap();
        let call = |args: J| crate::tools::query::tool_find_similar(&k, &args).unwrap();
        let exact = call(json!({"subject":"alice","text":seed.to_hex(),"route":"auto"}));
        assert_eq!(exact["routing"]["selected"], "exact");
        assert_eq!(exact["results"][0]["koid"], seed.to_hex());
        assert_eq!(exact["routing"]["embedding_generated"], false);
        let graph = call(
            json!({"subject":"alice","text":format!("related to {}",seed.to_hex()),"route":"auto","rel_type":"references","direction":"outbound"}),
        );
        assert_eq!(graph["routing"]["selected"], "graph");
        assert_eq!(graph["results"][0]["koid"], target.to_hex());
        assert_eq!(graph["routing"]["dense_retrieval"], false);
        let alias = call(
            json!({"subject":"alice","text":"Invoice ZX related records","route":"auto","linked_entities":[seed.to_hex()],"rel_type":"references"}),
        );
        assert_eq!(alias["routing"]["selected"], "hybrid_plus_graph");
        assert!(alias["graph_context"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["koid"] == target.to_hex()));
        let default_route = call(json!({"subject":"alice","text":"Invoice ZX"}));
        assert_eq!(default_route["routing"]["requested"], "auto");
        let legacy = call(json!({"subject":"alice","text":"Invoice ZX","fusion":"rrf"}));
        assert!(legacy.get("routing").is_none());
    }

    #[test]
    fn automatic_semantic_search_uses_hybrid_and_explicit_vector_is_strict() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10000)),
            23,
        )
        .unwrap();
        let owner = Subject::new("alice");
        let id = fixture(&k, &owner, "invoice receipt", "note");
        let query = json!({"subject":"alice", "text":"Find semantically similar invoice receipt", "route":"auto", "type_name":"note"});
        let result = crate::tools::query::tool_find_similar(&k, &query).unwrap();
        assert_eq!(result["routing"]["selected"], "hybrid");
        assert_eq!(result["routing"]["effective"], "hybrid");
        assert!(result["routing"]["fallback"].is_null());
        let mut query = query;
        query["vector"] = json!([1.0, 0.0]);
        query["embedding_model"] = json!("no-vectors");
        let result = crate::tools::query::tool_find_similar(&k, &query).unwrap();
        assert_eq!(result["routing"]["effective"], "hybrid");
        assert!(result["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["koid"] == id.to_hex()));
        query["route"] = json!("vector");
        let result = crate::tools::query::tool_find_similar(&k, &query).unwrap();
        assert_eq!(result["routing"]["effective"], "vector");
        assert_eq!(result["results"], json!([]));
    }

    #[test]
    fn automatic_post_hybrid_keeps_flat_order_and_expands_distinct_graph_hits() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10000)),
            24,
        )
        .unwrap();
        let owner = Subject::new("alice");
        let a = fixture(&k, &owner, "invoice payment one", "note");
        let b = fixture(&k, &owner, "invoice payment two", "note");
        let c = fixture(&k, &owner, "approval record", "note");
        k.relate(RelateRequest::new(owner.clone(), a, b, "references"))
            .unwrap();
        k.relate(RelateRequest::new(owner, b, c, "references"))
            .unwrap();
        let request =
            json!({"subject":"alice", "text":"invoice payment", "type_name":"note","k":2});
        let auto = crate::tools::query::tool_find_similar(&k, &request).unwrap();
        let mut baseline = request;
        baseline["route"] = json!("hybrid");
        let hybrid = crate::tools::query::tool_find_similar(&k, &baseline).unwrap();
        assert_eq!(auto["results"], hybrid["results"]);
        assert_eq!(auto["routing"]["selected"], "hybrid_plus_graph");
        assert_eq!(auto["graph_context"].as_array().unwrap().len(), 1);
        assert_eq!(auto["graph_context"][0]["koid"], c.to_hex());
    }

    #[test]
    fn default_route_preserves_legacy_result_limit_and_fusion_override() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10000)),
            25,
        )
        .unwrap();
        let owner = Subject::new("alice");
        for n in 0..6 {
            fixture(&k, &owner, &format!("invoice payment {n}"), "note");
        }
        let auto = crate::tools::query::tool_find_similar(
            &k,
            &json!({"subject":"alice","text":"invoice payment"}),
        )
        .unwrap();
        assert_eq!(auto["routing"]["requested"], "auto");
        assert_eq!(auto["results"].as_array().unwrap().len(), 5);
        let explicit = crate::tools::query::tool_find_similar(
            &k,
            &json!({"subject":"alice","text":"invoice payment","route":"hybrid"}),
        )
        .unwrap();
        assert_eq!(explicit["routing"]["effective"], "hybrid");
        assert_eq!(explicit["results"].as_array().unwrap().len(), 6);
        let legacy = crate::tools::query::tool_find_similar(
            &k,
            &json!({"subject":"alice","text":"invoice payment","fusion":"rrf"}),
        )
        .unwrap();
        assert!(legacy.get("routing").is_none());
        assert_eq!(legacy["results"].as_array().unwrap().len(), 5);
        let large = crate::tools::query::tool_find_similar(
            &k,
            &json!({"subject":"alice","text":"invoice payment","k":101}),
        )
        .unwrap();
        assert!(large.get("routing").is_none());
        assert_eq!(large["results"].as_array().unwrap().len(), 6);
    }

    #[test]
    fn routed_graph_enforces_filters_and_bounded_requests() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10000)),
            22,
        )
        .unwrap();
        let owner = Subject::new("alice").in_tenant("tenant-a");
        let seed = fixture(&k, &owner, "Order A", "note");
        let target = fixture(&k, &owner, "Order B", "other");
        k.relate(RelateRequest::new(
            owner.clone(),
            seed,
            target,
            "references",
        ))
        .unwrap();
        let query = json!({"subject":"alice","tenant":"tenant-a","text":"Order A","linked_entities":[seed.to_hex()],"route":"graph","type_name":"note"});
        let result = crate::tools::query::tool_find_similar(&k, &query).unwrap();
        assert_eq!(result["results"], json!([]));
        let mut other = query.clone();
        other["tenant"] = json!("tenant-b");
        assert!(crate::tools::query::tool_find_similar(&k, &other).is_err());
        let mut oversized = query.clone();
        oversized["max_hops"] = json!(2);
        assert!(crate::tools::query::tool_find_similar(&k, &oversized).is_err());
        assert!(crate::tools::query::tool_find_similar(&k, &json!({"route":"typo"})).is_err());
    }
}
