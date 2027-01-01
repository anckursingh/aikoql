//! MCP tool implementations — extracted from main.rs (R7 modularization).
//! No behavior changes.

use crate::helpers::*;
use crate::session::*;
use crate::{
    json, ExtensionMap, FuseMode, IndexStatusKind, IrOp, IrPlan, KError, Kernel, Metadata,
    Ordering, Origin, PropertyMap, ReferentialPolicy, RememberRequest, SimilarityQuery, Value, J,
    STREAM_ID,
};
use std::time::Duration;
pub(crate) fn tool_aikoql(k: &Kernel, args: &J) -> Result<J, String> {
    execute_statement(k, args, false)
}

/// The offline CLI can publish starter objects readable within its tenant.
pub(crate) fn execute_statement(k: &Kernel, args: &J, shared_create: bool) -> Result<J, String> {
    args.get("query")
        .and_then(|q| q.as_str())
        .ok_or("missing argument: query")?;
    let bound = crate::params::tool_query(args)?;
    let source = bound.as_str();
    let subject = args
        .get("subject")
        .and_then(|s| s.as_str())
        .unwrap_or("query-user");
    // R9: full caller identity (roles + tenant) from the session-injected args.
    let caller = subject_of(args);
    let stmt = aikoql_compiler::parser::parse(source).map_err(|e| e.to_string())?;

    if args.get("read_only").and_then(J::as_bool) == Some(true)
        && !matches!(&stmt, aikoql_compiler::parser::ast::Statement::Match(_))
    {
        return Err("read_only requires a MATCH query".into());
    }

    if shared_create
        && (caller.tenant.is_none()
            || !matches!(stmt, aikoql_compiler::parser::ast::Statement::Create(_)))
    {
        return Err("--shared requires a tenant-scoped CREATE".into());
    }

    // CREATE/UPDATE/DELETE are executed directly, not via IR.
    if let aikoql_compiler::parser::ast::Statement::Create(create) = &stmt {
        let mut props = PropertyMap::new();
        for (k, v) in &create.properties {
            props.insert(k.clone(), compiler_expr_to_value(v));
        }
        let r = k
            .remember(RememberRequest {
                context: caller.clone().into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: create.entity.clone(),
                    // R9: tenant-scoped sessions create within their tenant.
                    tenant: caller.tenant.clone(),
                    schema_version: 1,
                    tags: vec![],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                security: shared_create.then(|| aikoql_kernel::SecurityDescriptor {
                    owner: caller.name.clone(),
                    acl: vec![aikoql_kernel::AclEntry {
                        principal: "*".into(),
                        action: aikoql_kernel::Action::Read,
                        effect: aikoql_kernel::Effect::Allow,
                    }],
                    classification: None,
                }),
                extensions: ExtensionMap::new(),
                origin: Origin::Human,
                note: None,
                referential_policy: ReferentialPolicy::default(),
            })
            .map_err(|e| e.to_string())?;
        return Ok(
            json!({"koid": r.koid.to_hex(), "version": r.version, "commit_ts": commit_ts_millis(r.commit_ts)}),
        );
    }

    let mode = crate::semantic_query::Mode::parse(args.get("mode").and_then(|m| m.as_str()))?;
    let mut caller = caller;
    caller.name = subject.to_string();
    if args.get("explain").and_then(|e| e.as_bool()) == Some(true) {
        let compiled = crate::semantic_query::compile(
            source,
            &caller,
            None,
            &crate::OntologyRegistry::empty(),
        )?;
        return Ok(json!({"query": source, "semantic": crate::semantic_query::explain(&compiled)}));
    }
    let explicit_semantic = args.get("mode").and_then(|m| m.as_str()) == Some("semantic");
    // P1-3 red-team: an unknown `provenance` value must be refused, never silently
    // treated as "no per-row provenance" (a typo like "rows" would otherwise vanish).
    let per_row = match args.get("provenance") {
        None => false,
        Some(J::String(s)) if s == "row" => true,
        Some(_) => return Err("provenance must be \"row\" when set".into()),
    };
    Ok(semantic_answer(k, source, &caller, mode, true, explicit_semantic, per_row)?.to_json())
}

/// `source` answered for `caller` through its tenant's ontology, as MCP shapes rows.
fn semantic_answer(
    k: &Kernel,
    source: &str,
    caller: &crate::Subject,
    mode: crate::semantic_query::Mode,
    strict: bool,
    explicit_semantic: bool,
    per_row: bool,
) -> Result<crate::semantic_query::Answer, String> {
    let compiled =
        crate::semantic_query::compile(source, caller, None, &crate::OntologyRegistry::empty())?;
    let mut answer = crate::semantic_query::run(
        k,
        &compiled,
        mode,
        crate::semantic_query::Shape {
            extensions: true,
            per_row_provenance: per_row,
        },
        caller.tenant.as_deref(),
    )?;
    if strict && answer.rows.is_empty() {
        crate::semantic_query::check_known(k, &compiled, caller)?;
    }
    if explicit_semantic {
        answer
            .warnings
            .extend(crate::semantic_query::semantic_not_applied(&compiled));
    }
    Ok(answer)
}

/// Compile + execute a read statement and return the results JSON array
/// (the rows without the `{"results": ...}` wrapper). Shared by
/// `tool_aikoql` and the AG-40 live-query evaluation loop.
pub(crate) fn execute_readonly(
    k: &Kernel,
    source: &str,
    subject: &str,
    roles: &[String],
    tenant: Option<&str>,
) -> Result<J, String> {
    let caller = crate::Subject::scoped(subject.into(), roles.to_vec(), tenant.map(String::from));
    // a live query over a type with no objects yet is waiting for them, not wrong
    let answer = semantic_answer(
        k,
        source,
        &caller,
        crate::semantic_query::Mode::Semantic,
        false,
        false,
        false,
    )?;
    Ok(answer.rows.into())
}

/// Execute an aikoql query and chunk the results for streaming (MRFC-0040 #5).
/// Returns (chunks, stream_id). Chunk 0 is sent as the JSON-RPC response;
/// remaining chunks are sent as notification frames.
pub(crate) fn execute_stream_query(
    k: &Kernel,
    query: &str,
    subject: &str,
    roles: &[String],
    tenant: Option<&str>,
    mode: crate::semantic_query::Mode,
) -> Result<(Vec<J>, String), String> {
    // R9: the plan carries the caller's roles and tenant
    let caller = crate::Subject::scoped(subject.into(), roles.to_vec(), tenant.map(String::from));
    let rows = semantic_answer(k, query, &caller, mode, true, false, false)?.rows;
    const CHUNK_SIZE: usize = 100;
    let chunks: Vec<J> = rows.chunks(CHUNK_SIZE).map(|c| json!(c)).collect();
    let stream_id = format!("stream-{}", STREAM_ID.fetch_add(1, Ordering::Relaxed));
    Ok((chunks, stream_id))
}

pub(crate) fn compiler_expr_to_value(e: &aikoql_compiler::parser::ast::Expr) -> Value {
    match e {
        aikoql_compiler::parser::ast::Expr::String(s) => Value::Text(s.clone()),
        aikoql_compiler::parser::ast::Expr::Number(n) => Value::Float(*n),
        aikoql_compiler::parser::ast::Expr::Bool(b) => Value::Bool(*b),
        aikoql_compiler::parser::ast::Expr::Null => Value::Null,
    }
}

/// Wait up to `ms` for the index maintainer to drain (a broken index is
/// skipped: answers still come, and lag is surfaced per hit).
pub(crate) fn wait_fresh(k: &Kernel, ms: u64) {
    if let Some(m) = k.index_maintainer() {
        let healthy = m
            .status(k)
            .map(|s| s.status != IndexStatusKind::Error)
            .unwrap_or(true);
        if healthy {
            let _ = m.wait_caught_up(k, Duration::from_millis(ms));
        }
    }
}

pub(crate) fn tool_find_similar(k: &Kernel, args: &J) -> Result<J, String> {
    // Automatic routing is the default for bounded retrieval. Existing explicit
    // fusion modes and legacy requests outside the routing limit keep their
    // established execution path unless a route is supplied.
    let legacy_limit = args
        .get("k")
        .and_then(J::as_u64)
        .is_some_and(|k| !(1..=100).contains(&k));
    if args.get("route").is_some()
        || (args.get("fusion").and_then(J::as_str).is_none() && !legacy_limit)
    {
        return crate::tools::routed_query::find(k, args);
    }
    // P5-M27 (IDX-P1-02): freshness is the client's choice. The default is
    // query-now — index_lag_ms is reported per hit — and an explicit
    // wait_for_freshness_ms waits here, once, ahead of both paths.
    if let Some(ms) = args.get("wait_for_freshness_ms").and_then(|v| v.as_u64()) {
        wait_fresh(k, ms);
    }
    // IR path: when type_name is explicit, compile to IR and execute via runtime.
    if let Some(type_name) = args.get("type_name").and_then(|t| t.as_str()) {
        let subject = args
            .get("subject")
            .and_then(|s| s.as_str())
            .unwrap_or("mcp-agent");
        let k_req = args.get("k").and_then(|v| v.as_u64()).unwrap_or(5) as usize;
        let text = args.get("text").and_then(|t| t.as_str());
        let vector = parse_vector(args)?;
        let model = args.get("embedding_model").and_then(|t| t.as_str());

        let mut ops = vec![IrOp::Scan {
            type_name: type_name.into(),
            subject: subject.into(),
            roles: args
                .get("roles")
                .and_then(|r| r.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                // justified: absent roles param → empty role list
                .unwrap_or_default(),
            tenant: args
                .get("tenant")
                .and_then(|t| t.as_str())
                .map(String::from),
        }];
        if let Some(ref v) = vector {
            ops.push(IrOp::AnnSearch {
                vector: v.clone(),
                query_text: None,
                embedding_model: model.map(String::from),
                k: k_req,
            });
        }
        if let Some(t) = text {
            ops.push(IrOp::TextSearch {
                query: t.into(),
                k: k_req,
                scoring: None,
            });
        }
        if vector.is_some() && text.is_some() {
            let mode = match args.get("fusion").and_then(|f| f.as_str()).unwrap_or("rrf") {
                "vector" => FuseMode::VectorOnly,
                "text" => FuseMode::TextOnly,
                "weighted" => FuseMode::Weighted { wv: 0.5, wt: 0.5 },
                _ => FuseMode::Rrf { k0: 60 },
            };
            ops.push(IrOp::Fuse { mode });
        }
        let raw = IrPlan::new(ops).with_description(format!("find_similar type={}", type_name));
        let plan = aikoql_compiler::planner::Planner::optimize(&raw);
        let result = aikoql_runtime::Interpreter::execute(k, &plan).map_err(|e| e.to_string())?;
        // P5-M27 (IDX-P1-02): report the real maintainer lag, not a hardcoded 0.
        let lag_ms = k
            .index_maintainer()
            .map(|m| m.lag(k).unwrap_or(0))
            .unwrap_or(0);
        return match result {
            aikoql_runtime::RowSet::Scored(scored) => Ok(json!({
                "results": scored.iter().map(|(koid, score, tn, version)| json!({
                    "koid": koid.to_hex(),
                    "score": score,
                    "index_lag_ms": lag_ms,
                    "type_name": tn,
                    "version": version
                })).collect::<Vec<_>>()
            })),
            _ => Err("find_similar did not produce scored results".into()),
        };
    }

    // Fallback: no type_name — use kernel's find_similar for cross-type search.
    let fusion = parse_fusion(args);
    let vector = parse_vector(args)?;
    let res = k
        .find_similar(SimilarityQuery {
            context: subject_of(args).into(),
            filter: None,
            text: args.get("text").and_then(|t| t.as_str()).map(String::from),
            vector,
            embedding_model: args
                .get("embedding_model")
                .and_then(|t| t.as_str())
                .map(String::from),
            k: args.get("k").and_then(|v| v.as_u64()).unwrap_or(5) as usize,
            fusion,
        })
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "results": res.iter().map(|s| json!({
            "koid": s.ko.koid.to_hex(),
            "score": s.score,
            "index_lag_ms": s.index_lag_ms,
            "type_name": s.ko.metadata.type_name,
            "version": s.ko.version
        })).collect::<Vec<_>>()
    }))
}

/// Reciprocal-rank fusion of ranked lists (k0 = 60): a key's score is the sum of `1/(60 + rank)` over the lists it is in,
/// scaled so the best is exactly 1.0. One scale for the caller, non-increasing in the returned order; a tie keeps the
/// key that appeared first (earlier list, earlier rank).
pub(crate) fn rrf_fuse<K: Ord + Clone>(lists: &[Vec<K>]) -> Vec<(K, f32)> {
    let weighted: Vec<(Vec<K>, f32)> = lists.iter().map(|l| (l.clone(), 1.0)).collect();
    rrf_fuse_weighted(&weighted)
}

/// `rrf_fuse` with a weight per list: a key's score is the sum of `weight / (60 + rank)` over the lists it is in, scaled so the best
/// is 1.0 (unless every score is 0). A list weighted 0 adds nothing; weights of 1.0 everywhere are exactly `rrf_fuse`.
pub(crate) fn rrf_fuse_weighted<K: Ord + Clone>(lists: &[(Vec<K>, f32)]) -> Vec<(K, f32)> {
    let mut order: Vec<K> = Vec::new();
    let mut score: std::collections::BTreeMap<K, f32> = Default::default();
    for (list, weight) in lists {
        for (i, key) in list.iter().enumerate() {
            let e = score.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                0.0
            });
            *e += weight / (61.0 + i as f32);
        }
    }
    let mut out: Vec<(K, f32)> = order
        .into_iter()
        .map(|k| {
            let s = score[&k];
            (k, s)
        })
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1)); // stable: ties keep first-seen order
    let top = out.first().map_or(1.0, |x| x.1);
    if top > 0.0 {
        out.into_iter().map(|(k, s)| (k, s / top)).collect()
    } else {
        out
    }
}

/// The entity walk for a search that has no reranker: the first stage's best `KEEP_TOP` stay, the walk's best find is fourth, the next
/// hits up to `WALK_SEEDS` follow as they were, and everything below is the fusion of the first stage's order with the walk's, so the
/// walk's other finds reach the answer too (without that a ten-result search loses recall: dev split, 2Wiki recall@10 84.2 against
/// 90.7). Scores are each memory's fused score held non-increasing. Without a walk start (no hits), a find or a leg entry, the hits
/// are unchanged.
pub(crate) fn promote_walk_find(
    hits: Vec<crate::ScoredKO>,
    leg: &crate::tools::entity_graph::EntityLeg,
) -> Vec<crate::ScoredKO> {
    if hits.is_empty() {
        return hits; // nothing to walk from: the question's entities alone do not make an answer
    }
    let order: Vec<aikoql_kernel::KOID> = hits.iter().map(|h| h.ko.koid).collect();
    let top: Vec<aikoql_kernel::KOID> = order.iter().take(WALK_SEEDS).copied().collect();
    let walk = leg.ranked(&top, WALK_LIST, true);
    let mut ranked: Vec<aikoql_kernel::KOID> = order.iter().take(KEEP_TOP).copied().collect();
    let found: Vec<aikoql_kernel::KOID> = walk
        .iter()
        .filter(|k| !top.contains(k) && !ranked.contains(k))
        .take(PROMOTE)
        .copied()
        .collect();
    if found.is_empty() {
        return hits;
    }
    ranked.extend(found);
    let fused = rrf_fuse(&[order.clone(), walk]);
    let own: std::collections::BTreeMap<aikoql_kernel::KOID, f32> = fused.iter().cloned().collect();
    let below = order
        .iter()
        .skip(KEEP_TOP)
        .take(WALK_SEEDS - KEEP_TOP)
        .copied()
        .chain(fused.iter().map(|(k, _)| *k))
        .collect::<Vec<_>>();
    for k in below {
        if !ranked.contains(&k) {
            ranked.push(k);
        }
    }
    let mut by_koid: std::collections::BTreeMap<aikoql_kernel::KOID, crate::ScoredKO> =
        hits.into_iter().map(|h| (h.ko.koid, h)).collect();
    let mut ceiling = f32::MAX;
    ranked
        .into_iter()
        .filter_map(|koid| {
            // a memory the walk reached that the first stage did not return comes from the leg, which holds only what the caller may read
            let mut h = by_koid.remove(&koid).or_else(|| {
                leg.ko(&koid).map(|ko| crate::ScoredKO {
                    ko: ko.clone(),
                    score: 0.0,
                    index_lag_ms: 0,
                    vector_score: None,
                    text_score: None,
                })
            })?;
            ceiling = own.get(&koid).copied().unwrap_or(0.0).min(ceiling);
            h.score = ceiling;
            Some(h)
        })
        .collect()
}

/// MEM-RYW — the semantic search `recall` and `memory_search` run when the question embeds: the vector list and the
/// text list fused by reciprocal rank, so a memory both lists like beats one only a single list ranks first. On
/// HotpotQA (500 questions, 4,896 paragraphs, same input to every system) the earlier vector-led order found both
/// supporting paragraphs in the top 5 for 49.4% of questions against 58.6% for plain hybrid retrieval (p < 0.001); fused
/// it finds 59.2%. A memory with no vector yet (written a moment ago, `embed` attaches it asynchronously) is only in the
/// text list; it stands in for a vector list at its text rank, so an agent always reads its own writes.
pub(crate) fn vector_led(
    k: &Kernel,
    q: SimilarityQuery,
) -> aikoql_kernel::KResult<Vec<crate::ScoredKO>> {
    let want = q.k;
    let vector_hits = k.find_similar(SimilarityQuery {
        fusion: crate::Fusion::VectorOnly,
        ..q.clone()
    })?;
    // the keyword leg sees only the content words: counting "of" and "the" pulls the wrong memory to the top of a
    // paraphrased question (nothing to match means no keyword leg, not a stopword leg)
    let words = q
        .text
        .as_deref()
        .map(aikoql_ingestion::content_words)
        .unwrap_or_default();
    let text_hits = if words.is_empty() {
        Vec::new()
    } else {
        k.find_similar(SimilarityQuery {
            vector: None,
            text: Some(words),
            fusion: crate::Fusion::TextOnly,
            ..q
        })?
    };
    let has_vector = |h: &crate::ScoredKO| {
        h.ko.semantic
            .as_ref()
            .is_some_and(|s| s.embedding.is_some())
    };
    // a memory with no vector yet is in no vector list, so it stands in for one at its text rank: without that, a
    // memory written a moment ago would be crowded out by embedded ones that match only weakly
    let pending: Vec<_> = text_hits
        .iter()
        .filter(|h| h.score > 0.0 && !has_vector(h))
        .map(|h| h.ko.koid)
        .collect();
    let mut by_koid: std::collections::BTreeMap<aikoql_kernel::KOID, crate::ScoredKO> =
        Default::default();
    let mut lists: Vec<Vec<aikoql_kernel::KOID>> = Vec::new();
    for hits in [vector_hits, text_hits] {
        let mut list = Vec::new();
        for h in hits.into_iter().filter(|h| h.score > 0.0) {
            list.push(h.ko.koid);
            by_koid.entry(h.ko.koid).or_insert(h);
        }
        lists.push(list);
    }
    lists.push(pending);
    // the vector list and the pending list (a memory with no vector yet, standing in for one) count fully; the keyword list counts
    // `text_weight()` (1.0 unless the embedder is strong enough to want less)
    let weights = [1.0, text_weight(), 1.0];
    let weighted: Vec<(Vec<aikoql_kernel::KOID>, f32)> = lists.into_iter().zip(weights).collect();
    // each hit's score becomes its fused rank score: memory_search's MMR divides by the top score
    Ok(rrf_fuse_weighted(&weighted)
        .into_iter()
        .take(want)
        .filter_map(|(koid, r)| {
            by_koid.remove(&koid).map(|mut h| {
                h.score = r;
                h
            })
        })
        .collect())
}

/// How much the keyword list counts in the fusion of a search, against 1.0 for the vector list. 1.0 is the plain fusion (the default,
/// and the right one for the small default embedder); a strong embedder does better with less, measured on HotpotQA, 2Wiki and
/// MuSiQue (benchmarks/results/hipporag-comparison). Set once at start from `--text-weight`.
static TEXT_WEIGHT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3f80_0000); // 1.0f32

pub(crate) fn set_text_weight(w: f32) {
    TEXT_WEIGHT.store(w.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn text_weight() -> f32 {
    f32::from_bits(TEXT_WEIGHT.load(std::sync::atomic::Ordering::Relaxed))
}

/// The reranking model, when one is loaded: a cross-encoder that re-scores the fused top candidates. Held server-wide.
static RERANKER: std::sync::LazyLock<
    std::sync::RwLock<Option<std::sync::Arc<dyn aikoql_semantic::Reranker>>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(None));

pub(crate) fn set_reranker(r: Option<std::sync::Arc<dyn aikoql_semantic::Reranker>>) {
    // justified: RwLock poison is unrecoverable
    *RERANKER.write().unwrap() = r;
}

pub(crate) fn reranker() -> Option<std::sync::Arc<dyn aikoql_semantic::Reranker>> {
    // justified: RwLock poison is unrecoverable
    RERANKER.read().unwrap().clone()
}

/// How many fused candidates the reranker reads; the cost is linear in this number. Offline on HotpotQA, 30 gives
/// 69.6% / 85.8% (both gold in the top 5 / 10) against 70.2% / 87.2% for 50, with 40% less work.
pub(crate) const RERANK_POOL: usize = 30;

/// Reranker logits as a rank scale: indices best first (ties keep their order), each with `sigmoid(logit)` as its score,
/// in (0, 1]. `mmr_rerank` divides by the top score, so raw logits (negative for most passages) would zero every
/// relevance and turn diversification into a pure novelty ordering.
pub(crate) fn rerank_scores(logits: &[f32]) -> Vec<(usize, f32)> {
    let mut order: Vec<(usize, f32)> = logits
        .iter()
        .enumerate()
        .map(|(i, l)| (i, (1.0 / (1.0 + (-l).exp())).max(f32::MIN_POSITIVE)))
        .collect();
    order.sort_by(|a, b| b.1.total_cmp(&a.1)); // stable
    order
}

/// Re-score the first `RERANK_POOL` hits with `reranker` and put them in its order; the rest follow unchanged. A
/// reranker that fails leaves the first-stage order alone, because a lookup must not fail on a ranking refinement.
pub(crate) fn rerank_hits(
    reranker: &dyn aikoql_semantic::Reranker,
    query: &str,
    mut hits: Vec<crate::ScoredKO>,
) -> Vec<crate::ScoredKO> {
    let pool = hits.len().min(RERANK_POOL);
    let rest = hits.split_off(pool);
    let texts: Vec<String> = hits
        .iter()
        .map(|h| aikoql_kernel::knowledge::scoring::ko_text(&h.ko))
        .collect();
    let docs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let logits = match reranker.score(query, &docs) {
        Ok(l) if l.len() == hits.len() => l,
        Ok(_) | Err(_) => {
            hits.extend(rest);
            return hits;
        }
    };
    let mut slots: Vec<Option<crate::ScoredKO>> = hits.into_iter().map(Some).collect();
    let mut out: Vec<crate::ScoredKO> = rerank_scores(&logits)
        .into_iter()
        .filter_map(|(i, score)| {
            slots[i].take().map(|mut h| {
                h.score = score;
                h
            })
        })
        .collect();
    // the rest keep their order and sit strictly below the reranked pool, on the same (0, 1] scale
    let floor = out.last().map_or(1.0, |h| h.score);
    out.extend(rest.into_iter().map(|mut h| {
        h.score *= floor;
        h
    }));
    out
}

/// The entity extractor, when one is loaded: it tags each memory with the entities it mentions at write time and the
/// question at search time. Held server-wide.
/// Tests that set the process-wide reranker or entity extractor, and tests that search while a provider is attached,
/// hold this so one never sees the other's model.
#[cfg(test)]
pub(crate) static TEST_STATICS: std::sync::Mutex<()> = std::sync::Mutex::new(());

static ENTITY_EXTRACTOR: std::sync::LazyLock<
    std::sync::RwLock<Option<std::sync::Arc<dyn aikoql_semantic::EntityExtractor>>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(None));

pub(crate) fn set_entity_extractor(
    e: Option<std::sync::Arc<dyn aikoql_semantic::EntityExtractor>>,
) {
    // justified: RwLock poison is unrecoverable
    *ENTITY_EXTRACTOR.write().unwrap() = e;
}

pub(crate) fn entity_extractor() -> Option<std::sync::Arc<dyn aikoql_semantic::EntityExtractor>> {
    // justified: RwLock poison is unrecoverable
    ENTITY_EXTRACTOR.read().unwrap().clone()
}

/// How many memories the entity walk adds to the reranker's pool (each costs about 20 ms of reranking), how many it ranks
/// for the final fusion, and how many of the top reranked memories start it. Offline on HotpotQA (questions 500-999, entities from this extractor) the
/// whole shape finds both supporting paragraphs in the top 10 for 93.6% of questions against 86.0% reranked alone.
const WALK_ADD: usize = 5;
const WALK_LIST: usize = 30;
const WALK_SEEDS: usize = 5;
/// The reranker's best KEEP_TOP stay where they are, and the walk's best PROMOTE find(s) follow them, ahead of the rest. A find
/// the walk makes is usually the bridge passage of a multi-hop question, which the reranker (trained on single-hop relevance)
/// scores low: left behind the reranker's top five it never reaches the top five. Chosen on a dev split disjoint from the test
/// questions: one find after the top three lifts 2WikiMultiHopQA recall@5 from 73.0 to 80.7 (better on 124 questions, worse on
/// 18) with recall@2 unchanged on all three datasets and HotpotQA and MuSiQue recall@5 not lower; two finds cost HotpotQA 3 points.
const KEEP_TOP: usize = 3;
const PROMOTE: usize = 1;

/// `rerank_hits`, then the entity walk: it starts from the question's entities and the best reranked memories, its top
/// `WALK_ADD` memories the first stage missed join the reranker's pool (scored with the same model, so the scores
/// mix), and the walk's order is fused in below the reranker's best five. Without a leg this is `rerank_hits`.
pub(crate) fn rerank_hits_graph(
    reranker: &dyn aikoql_semantic::Reranker,
    query: &str,
    mut hits: Vec<crate::ScoredKO>,
    leg: Option<&crate::tools::entity_graph::EntityLeg>,
) -> Vec<crate::ScoredKO> {
    let Some(leg) = leg else {
        return rerank_hits(reranker, query, hits);
    };
    let pool = hits.len().min(RERANK_POOL);
    let rest = hits.split_off(pool);
    // a reranker that fails leaves the first-stage order alone
    let Some(mut scored) = score_hits(reranker, query, hits.clone()) else {
        hits.extend(rest);
        return hits;
    };
    let top: Vec<aikoql_kernel::KOID> = scored
        .iter()
        .take(WALK_SEEDS)
        .map(|(h, _)| h.ko.koid)
        .collect();
    let mut extra = Vec::new();
    for koid in leg.ranked(&top, WALK_ADD, false) {
        if scored.iter().all(|(h, _)| h.ko.koid != koid) {
            if let Some(ko) = leg.ko(&koid) {
                extra.push(crate::ScoredKO {
                    ko: ko.clone(),
                    score: 0.0,
                    index_lag_ms: 0,
                    vector_score: None,
                    text_score: None,
                });
            }
        }
    }
    if let Some(more) = score_hits(reranker, query, extra) {
        scored.extend(more);
        scored.sort_by(|a, b| b.1.total_cmp(&a.1)); // stable
    }
    let order: Vec<aikoql_kernel::KOID> = scored.iter().map(|(h, _)| h.ko.koid).collect();
    let walk = leg.ranked(&top, WALK_LIST, true);
    let mut by_koid: std::collections::BTreeMap<aikoql_kernel::KOID, crate::ScoredKO> =
        scored.into_iter().map(|(h, _)| (h.ko.koid, h)).collect();
    // the reranker's best KEEP_TOP stay (fusing everything cost 10 points of both-in-the-top-2 held out), the walk's best
    // find follows them, then the reranker's next hits and the walk-fused tail. A find is never one of the hits that started the
    // walk. Scores are each memory's own fused score, in rank order, so they stay one scale.
    let fused = rrf_fuse(&[order.clone(), walk.clone()]);
    let own: std::collections::BTreeMap<aikoql_kernel::KOID, f32> = fused.iter().cloned().collect();
    let mut ranked: Vec<aikoql_kernel::KOID> = order.iter().take(KEEP_TOP).copied().collect();
    let found: Vec<aikoql_kernel::KOID> = walk
        .iter()
        .filter(|k| !top.contains(k) && !ranked.contains(k))
        .take(PROMOTE)
        .copied()
        .collect();
    ranked.extend(found);
    let below = order
        .iter()
        .take(WALK_SEEDS)
        .copied()
        .chain(fused.iter().map(|(k, _)| *k))
        .collect::<Vec<_>>();
    for k in below {
        if !ranked.contains(&k) {
            ranked.push(k);
        }
    }
    // each memory keeps its own fused score, held down to the one before it so the scores stay non-increasing in the
    // order returned (a promoted find can sit above a memory the fusion scored higher)
    let mut ceiling = f32::MAX;
    let mut out: Vec<crate::ScoredKO> = ranked
        .into_iter()
        .take(RERANK_POOL + WALK_ADD)
        .filter_map(|koid| {
            let mut h = by_koid.remove(&koid).or_else(|| {
                leg.ko(&koid).map(|ko| crate::ScoredKO {
                    ko: ko.clone(),
                    score: 0.0,
                    index_lag_ms: 0,
                    vector_score: None,
                    text_score: None,
                })
            })?;
            ceiling = own[&koid].min(ceiling);
            h.score = ceiling;
            Some(h)
        })
        .collect();
    // `rest` (first-stage hits below the pool) must not repeat a memory already in the answer
    let in_out: std::collections::BTreeSet<aikoql_kernel::KOID> =
        out.iter().map(|h| h.ko.koid).collect();
    let rest: Vec<crate::ScoredKO> = rest
        .into_iter()
        .filter(|h| !in_out.contains(&h.ko.koid))
        .collect();
    let floor = out.last().map_or(1.0, |h| h.score);
    out.extend(rest.into_iter().map(|mut h| {
        h.score *= floor;
        h
    }));
    out
}

/// Each hit with the reranker's logit for it, or `None` if the reranker failed or answered the wrong number of times.
fn score_hits(
    reranker: &dyn aikoql_semantic::Reranker,
    query: &str,
    hits: Vec<crate::ScoredKO>,
) -> Option<Vec<(crate::ScoredKO, f32)>> {
    if hits.is_empty() {
        return Some(Vec::new());
    }
    let texts: Vec<String> = hits
        .iter()
        .map(|h| aikoql_kernel::knowledge::scoring::ko_text(&h.ko))
        .collect();
    let docs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let logits = reranker
        .score(query, &docs)
        .ok()
        .filter(|l| l.len() == hits.len())?;
    let mut scored: Vec<(crate::ScoredKO, f32)> = hits.into_iter().zip(logits).collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1)); // stable
    Some(scored)
}

/// The query's embedding, or why there is none. The model fails fast while
/// background enrichment holds it (T-44); a deliberate retrieval waits a
/// little before falling back to text-only — and says so.
pub(crate) fn embed_query(k: &Kernel, query: &str) -> (Option<Vec<f32>>, Option<String>) {
    embed_with_retry(|| k.embed_text(query, None))
}

pub(crate) fn embed_recall_query(
    k: &Kernel,
    args: &J,
    query: &str,
) -> (Option<Vec<f32>>, Option<String>) {
    let subject = subject_of(args);
    let run = args.get("run_id").and_then(J::as_str);
    embed_with_retry(|| k.embed_recall_text(&subject, run, query))
}

fn embed_with_retry(
    embed: impl Fn() -> aikoql_kernel::KResult<Vec<f32>>,
) -> (Option<Vec<f32>>, Option<String>) {
    let started = std::time::Instant::now();
    loop {
        match embed() {
            Ok(v) => return (Some(v), None),
            Err(KError::Retryable(_)) if started.elapsed() < Duration::from_millis(1500) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                // an HTTP client's error names the URL it called: never hand that to a caller
                tracing::warn!(error = %crate::helpers::scrub_urls(&e.to_string()), "query could not be embedded");
                // "no model configured" is a fixed sentence that says how to fix it; any other
                // error (an HTTP client's names a URL) is reduced to a generic reason.
                let why = match &e {
                    KError::UnsupportedOperation(msg) => msg.clone(),
                    _ => "the embedding model could not embed the query".to_string(),
                };
                return (None, Some(format!("text-only: {why}")));
            }
        }
    }
}

/// Classify a Knowledge Object into the four standard agentic memory layers.
/// Explicit `memory_type` property/extension takes precedence when valid.
pub(crate) fn classify_memory_type(ko: &aikoql_kernel::KnowledgeObject) -> &'static str {
    let explicit = ko
        .properties
        .get("memory_type")
        .or_else(|| ko.extensions.get("memory_type"))
        .and_then(|v| match v {
            Value::Text(t) => Some(t.as_str()),
            _ => None,
        });
    if let Some(m) = explicit {
        match m {
            "working" => return "working",
            "episodic" => return "episodic",
            "semantic" => return "semantic",
            "procedural" => return "procedural",
            _ => {}
        }
    }
    if matches!(
        ko.metadata.type_name.as_str(),
        "aikoql:lesson" | "aikoql:experience"
    ) {
        return "procedural";
    }
    if matches!(
        ko.properties.get("scope"),
        Some(Value::Text(s)) if s == "session"
    ) || matches!(
        ko.extensions.get("scope"),
        Some(Value::Text(s)) if s == "session"
    ) || ko.properties.contains_key("session_id")
    {
        return "working";
    }
    if matches!(
        ko.properties.get("kind"),
        Some(Value::Text(k)) if k == "episode" || k == "event" || k == "conversation"
    ) {
        return "episodic";
    }
    "semantic"
}

fn parse_memory_type(args: &J) -> Result<Option<&'static str>, String> {
    let Some(raw) = args.get("memory_type") else {
        return Ok(None);
    };
    let s = raw
        .as_str()
        .ok_or("invalid memory_type: expected string (working, episodic, semantic, procedural)")?;
    match s {
        "working" => Ok(Some("working")),
        "episodic" => Ok(Some("episodic")),
        "semantic" => Ok(Some("semantic")),
        "procedural" => Ok(Some("procedural")),
        other => Err(format!(
            "invalid memory_type '{}': expected one of working, episodic, semantic, procedural",
            other.chars().take(32).collect::<String>()
        )),
    }
}

/// Zero-dependency BPE-aware token estimator tuned for JSON recall items:
/// prose words split into ~4-char subwords, digits/hex runs into ~2-char chunks,
/// structural JSON punctuation counts individually, and multibyte UTF-8 chars
/// count at ~1 token per 2 bytes. More accurate than flat `bytes / 4` when
/// KOIDs, punctuation, or non-ASCII text dominate the response.
pub(crate) fn count_tokens_approx(text: &str) -> usize {
    let mut tokens = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c.is_ascii_alphanumeric() || c == '_' {
            let mut len = 1usize;
            let mut all_digit = c.is_ascii_digit();
            let mut all_hex = c.is_ascii_hexdigit();
            while let Some(&next) = chars.peek() {
                if next.is_ascii_alphanumeric() || next == '_' {
                    len += 1;
                    all_digit &= next.is_ascii_digit();
                    all_hex &= next.is_ascii_hexdigit();
                    chars.next();
                } else {
                    break;
                }
            }
            tokens += if (all_digit || all_hex) && len >= 8 {
                len.div_ceil(2)
            } else {
                len.div_ceil(4)
            };
        } else if c.is_ascii() {
            // Structural JSON / punctuation characters (`{`, `}`, `:`, `"`, `,`, etc.).
            tokens += 1;
        } else {
            tokens += c.len_utf8().div_ceil(2);
        }
    }
    tokens
}

/// Boost candidates connected via `relationships` to another positive-scoring
/// candidate in the same recall pool (`+0.05 * max_neighbor_score`). Purely
/// in-memory with zero extra I/O.
pub(crate) fn graph_boost_hits(mut hits: Vec<crate::ScoredKO>) -> Vec<crate::ScoredKO> {
    if hits.len() < 2 {
        return hits;
    }
    let scores: std::collections::HashMap<aikoql_kernel::KOID, f32> = hits
        .iter()
        .filter(|h| h.score > 0.0)
        .map(|h| (h.ko.koid, h.score))
        .collect();
    if scores.len() < 2 {
        return hits;
    }
    let mut best_neighbor: std::collections::HashMap<aikoql_kernel::KOID, f32> =
        std::collections::HashMap::new();
    for h in &hits {
        let Some(&src_score) = scores.get(&h.ko.koid) else {
            continue;
        };
        for rel in &h.ko.relationships {
            if rel.target != h.ko.koid {
                if let Some(&dst_score) = scores.get(&rel.target) {
                    let e1 = best_neighbor.entry(h.ko.koid).or_insert(0.0);
                    if dst_score > *e1 {
                        *e1 = dst_score;
                    }
                    let e2 = best_neighbor.entry(rel.target).or_insert(0.0);
                    if src_score > *e2 {
                        *e2 = src_score;
                    }
                }
            }
        }
    }
    for h in &mut hits {
        if h.score > 0.0 {
            if let Some(&nbr) = best_neighbor.get(&h.ko.koid) {
                h.score += 0.05 * nbr;
            }
        }
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits
}

/// AG-02: retrieval as one call — hybrid search (text, plus the query's
/// embedding when a model is loaded) over current truth, each item with
/// its status, authority, a provenance one-liner and the open conflicts
/// touching it, inside a token budget.
fn recall_requirements(
    args: &J,
) -> Result<Option<std::collections::BTreeSet<crate::KOID>>, String> {
    args.get("required_koids")
        .map(|value| {
            let ids = value
                .as_array()
                .filter(|ids| ids.len() <= 16)
                .ok_or("required_koids must be an array of up to 16 identifiers")?;
            ids.iter()
                .map(|id| {
                    let id = id
                        .as_str()
                        .ok_or("required_koids must contain identifiers")?;
                    crate::KOID::from_hex(id).map_err(|error| error.to_string())
                })
                .collect()
        })
        .transpose()
}

type RecallConflict = (String, String, String);

#[derive(Debug)]
struct HistoricalRecall {
    hits: Vec<crate::ScoredKO>,
    conflicts: Vec<RecallConflict>,
    conflicts_truncated: bool,
}

fn historical_recall(
    k: &Kernel,
    args: &J,
    required: Option<&std::collections::BTreeSet<crate::KOID>>,
    at: u64,
    workstream: Option<&str>,
    eligible: impl Fn(&crate::ScoredKO) -> bool,
    limit: usize,
) -> Result<HistoricalRecall, String> {
    let checkpoint = k
        .bounded_read_checkpoint()
        .map_err(|error| error.to_string())?;
    let journal = k.journal_head().map_err(|error| error.to_string())?;
    let subject = subject_of(args);
    let hidden = |error: &aikoql_kernel::KError| {
        matches!(
            error,
            aikoql_kernel::KError::NotFound(_) | aikoql_kernel::KError::AccessDenied { .. }
        )
    };
    use aikoql_kernel::knowledge::scoring::{ko_text, tokenize};
    let discovered = required.is_none();
    let query = args["query"].as_str().unwrap_or_default();
    let terms = tokenize(&aikoql_ingestion::content_words(query));
    let matches_workstream = |ko: &crate::KnowledgeObject| {
        workstream.is_none_or(|name| {
            matches!(ko.properties.get("workstream"), Some(Value::Text(value)) if value == name)
        })
    };
    let visible_at = |id: &crate::KOID,
                      current_allowed: &dyn Fn(&crate::KnowledgeObject) -> bool|
     -> Result<Option<crate::KnowledgeObject>, String> {
        // Require today's authorization as well as access to the selected historical version.
        let current = match k.get(subject.clone(), id) {
            Ok(ko) => ko,
            Err(error) if hidden(&error) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        if !current_allowed(&current)
            || current.lifecycle.state == aikoql_kernel::LifecycleState::Deleted
            || !crate::tools::memory::in_this_session(&current, args)
        {
            return Ok(None);
        }
        let historical = match k.get_as_of(subject.clone(), id, at) {
            Ok(Some(ko)) => ko,
            Ok(None) => return Ok(None),
            Err(error) if hidden(&error) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        Ok((historical.metadata.tenant == current.metadata.tenant
            && historical.lifecycle.state != aikoql_kernel::LifecycleState::Deleted
            && crate::tools::memory::in_this_session(&historical, args)
            && historical.valid_at(at))
        .then_some(historical))
    };
    let lookup = |id: &crate::KOID| -> Result<Option<crate::ScoredKO>, String> {
        let Some(historical) = visible_at(id, &|ko| {
            !discovered || ko.metadata.tenant == subject.tenant
        })?
        else {
            return Ok(None);
        };
        if (!discovered || historical.metadata.type_name == crate::tools::memory::MEMORY_TYPE)
            && matches_workstream(&historical)
        {
            let score = if discovered {
                tokenize(&ko_text(&historical)).intersection(&terms).count() as f32
            } else {
                1.0
            };
            if score == 0.0 {
                return Ok(None);
            }
            return Ok(Some(crate::ScoredKO {
                ko: historical,
                score,
                vector_score: None,
                text_score: None,
                index_lag_ms: 0,
            }));
        }
        Ok(None)
    };
    const PAGE: usize = 256;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let check_deadline = || {
        if std::time::Instant::now() >= deadline {
            return Err(KError::Retryable(
                "historical corpus scan exceeded its time budget".into(),
            )
            .to_string());
        }
        Ok(())
    };
    let mut hits = Vec::new();
    if let Some(required) = required {
        for id in required {
            check_deadline()?;
            hits.extend(lookup(id)?.filter(&eligible));
        }
    } else {
        let decision_rank = |hit: &crate::ScoredKO| {
            let authority = hit.ko.authority().map_or(0, |value| value.rank());
            let confidence = hit
                .ko
                .evidence()
                .iter()
                .map(|item| item.confidence)
                .fold(0.0, f32::max);
            (authority, confidence.to_bits())
        };
        let decision = args["intent"] == "decision";
        let mut cursor = None;
        loop {
            check_deadline()?;
            let page = k
                .tenant_type_koids_page(
                    subject.tenant.as_deref(),
                    crate::tools::memory::MEMORY_TYPE,
                    cursor.as_deref(),
                    PAGE,
                )
                .map_err(|error| error.to_string())?;
            if page.examined == 0 {
                break;
            }
            for id in &page.koids {
                check_deadline()?;
                hits.extend(lookup(id)?.filter(&eligible));
            }
            hits.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| {
                        if decision {
                            decision_rank(b).cmp(&decision_rank(a))
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    })
                    .then_with(|| a.ko.koid.cmp(&b.ko.koid))
            });
            hits.truncate(limit);
            cursor = page.last;
        }
        check_deadline()?;
    }
    let mut conflicts = Vec::new();
    let mut conflicts_truncated = false;
    let mut claims = std::collections::BTreeMap::<_, std::collections::BTreeSet<_>>::new();
    for hit in &hits {
        claims
            .entry(hit.ko.metadata.tenant.clone())
            .or_default()
            .insert(hit.ko.koid);
    }
    'partitions: for (tenant, relevant) in claims {
        match k.authorize_historical_conflict_scan(&subject, &tenant) {
            Ok(()) => {}
            Err(error) if hidden(&error) => continue,
            Err(error) => return Err(error.to_string()),
        }
        let mut cursor = None;
        loop {
            check_deadline()?;
            let page = k
                .tenant_type_koids_after_page(
                    tenant.as_deref(),
                    "aikoql:conflict",
                    cursor.as_ref(),
                    PAGE,
                )
                .map_err(|error| error.to_string())?;
            let Some(last) = page.koids.last() else { break };
            cursor = Some(*last);
            for id in &page.koids {
                check_deadline()?;
                let Some(conflict) = visible_at(id, &|ko| {
                    ko.metadata.tenant == tenant && ko.metadata.type_name == "aikoql:conflict"
                })?
                else {
                    continue;
                };
                if conflict.metadata.type_name != "aikoql:conflict"
                    || !matches!(conflict.extensions.get("resolution"), Some(Value::Text(s)) if s == "unresolved")
                {
                    continue;
                }
                let side = |property| match conflict.properties.get(property) {
                    Some(Value::Text(id)) => crate::KOID::from_hex(id).ok(),
                    _ => None,
                };
                let (Some(a), Some(b)) = (side("claim_a"), side("claim_b")) else {
                    continue;
                };
                if a == b || !(relevant.contains(&a) || relevant.contains(&b)) {
                    continue;
                }
                let visible_claim = |id| {
                    visible_at(id, &|ko| {
                        ko.metadata.tenant == tenant && matches_workstream(ko)
                    })
                    .map(|ko| {
                        ko.is_some_and(|ko| {
                            matches_workstream(&ko)
                                && eligible(&crate::ScoredKO {
                                    ko,
                                    score: 1.0,
                                    vector_score: None,
                                    text_score: None,
                                    index_lag_ms: 0,
                                })
                        })
                    })
                };
                if visible_claim(&a)? && visible_claim(&b)? {
                    if conflicts.len() == 128 {
                        conflicts_truncated = true;
                        break 'partitions;
                    }
                    conflicts.push((id.to_hex(), a.to_hex(), b.to_hex()));
                }
            }
        }
    }
    check_deadline()?;
    if k.journal_head().map_err(|error| error.to_string())? != journal {
        return Err(
            KError::Retryable("journal advanced during historical recall".into()).to_string(),
        );
    }
    if k.bounded_read_checkpoint()
        .map_err(|error| error.to_string())?
        != checkpoint
    {
        return Err(
            KError::Retryable("standby advanced during historical recall".into()).to_string(),
        );
    }
    Ok(HistoricalRecall {
        hits,
        conflicts,
        conflicts_truncated,
    })
}

pub(crate) fn tool_recall(k: &Kernel, args: &J) -> Result<J, String> {
    let query = args
        .get("query")
        .and_then(J::as_str)
        .filter(|q| !q.trim().is_empty())
        .ok_or("missing argument: query")?;
    let format = args.get("format").and_then(J::as_str);
    let handoff = format == Some("handoff");
    let automatic = format == Some("auto");
    let references = format == Some("references");
    let compact = matches!(format, Some("compact" | "handoff" | "auto" | "references"));
    let requirements = recall_requirements(args)?;
    let adaptive = args.get("adaptive").and_then(J::as_bool).unwrap_or(false);
    let workstream = crate::tools::memory::workstream_arg(args)?;
    if compact && query.len() > 4096 {
        return Err("compact recall query exceeds 4096 bytes".into());
    }
    let as_of = args
        .get("as_of_ms")
        .map(|value| {
            value
                .as_u64()
                .filter(|at| *at <= k.clock_now())
                .ok_or("as_of_ms must be a past epoch millisecond")
        })
        .transpose()?;
    let required_history = requirements
        .as_ref()
        .filter(|required| !required.is_empty());
    let historical_discovery = as_of.is_some() && required_history.is_none();
    if historical_discovery && query.len() > 4096 {
        return Err("historical workstream query exceeds 4096 bytes".into());
    }
    let intent = args.get("intent").and_then(J::as_str);
    let mut memory_type_want = parse_memory_type(args)?;
    if intent == Some("procedural") && memory_type_want.is_none() {
        memory_type_want = Some("procedural");
    }
    let k_req = args.get("k").and_then(J::as_u64).unwrap_or(10).clamp(1, 50) as usize;
    let max_tokens = args
        .get("max_tokens")
        .and_then(J::as_u64)
        .unwrap_or(2000)
        .max(100) as usize;
    if compact && max_tokens < 128 {
        return Err("compact recall needs a max_tokens budget of at least 128".into());
    }
    // an agent recalls right after it remembers: wait briefly by default
    let wait = args
        .get("wait_for_freshness_ms")
        .and_then(J::as_u64)
        .unwrap_or(1000);
    if as_of.is_none() {
        wait_fresh(k, if compact { wait.min(5000) } else { wait });
    }
    let subject = subject_of(args);
    let (vector, mut semantic_note) = if as_of.is_some() || (compact && args["fusion"] == "text") {
        (None, None)
    } else {
        embed_recall_query(k, args, query)
    };
    // While the background pass is still embedding (a first start, or a changed model), some
    // entries have no vector yet: say so instead of presenting a partly keyword-led answer as whole.
    if vector.is_some()
        && semantic_note.is_none()
        && crate::semantic_status_snapshot().state == "initializing"
    {
        semantic_note = Some(
            "the embedding index is still being built (see health); some entries match by keywords only until it finishes"
                .to_string(),
        );
    }
    let semantic = vector.is_some();
    let diversify = compact && workstream.is_some() && as_of.is_none();
    let mut candidate_limit = k_req * 2;
    if diversify {
        // Leave room for distinct records behind copies while keeping the result budget fixed.
        candidate_limit = (k_req * 4).max(24);
    }
    if semantic && args.get("fusion").is_none() && reranker().is_some() {
        candidate_limit = candidate_limit.max(RERANK_POOL * 2);
    }
    let q = SimilarityQuery {
        context: subject.clone().into(),
        filter: workstream.map(|name| aikoql_kernel::PropertyFilter {
            required: vec![("workstream".into(), Value::Text(name.into()))],
            ..Default::default()
        }),
        text: Some(query.to_string()),
        vector,
        // only this model's vectors: another model's, left from before a switch, mean nothing
        embedding_model: crate::helpers::current_vector_model(),
        k: candidate_limit,
        fusion: crate::Fusion::TextOnly,
    };
    // vector and keyword lists fused by reciprocal rank, the keyword leg on content words only (`vector_led`), with
    // memories not yet embedded ranked by text; an explicit fusion (e.g. rrf for an exact identifier) wins
    let search = |q: SimilarityQuery| match (args.get("fusion"), semantic) {
        (Some(_), _) => k.find_similar(SimilarityQuery {
            fusion: parse_fusion(args),
            ..q
        }),
        (None, true) => vector_led(k, q),
        (None, false) => k.find_similar(q),
    };
    let in_session = |h: &crate::ScoredKO| crate::tools::memory::in_this_session(&h.ko, args);
    let trust_want = args.get("trust").and_then(J::as_str);
    let eligible = |h: &crate::ScoredKO| {
        let ko = &h.ko;
        let is_procedural_sys = memory_type_want == Some("procedural")
            && matches!(
                ko.metadata.type_name.as_str(),
                "aikoql:lesson" | "aikoql:experience"
            );
        in_session(h)
            && (!ko.metadata.type_name.starts_with("aikoql:") || is_procedural_sys)
            && !matches!(ko.epistemic_status(), crate::EpistemicStatus::Superseded)
            && trust_want.is_none_or(|w| w == ko.trust_class())
            && memory_type_want.is_none_or(|want| want == classify_memory_type(ko))
    };
    let retrieval_started = std::time::Instant::now();
    let (hits, historical_conflicts, historical_conflicts_truncated) = if let Some(at) = as_of {
        let history = historical_recall(
            k,
            args,
            required_history,
            at,
            workstream,
            eligible,
            k_req + 1,
        )?;
        (history.hits, history.conflicts, history.conflicts_truncated)
    } else {
        (
            search(q.clone()).map_err(|error| error.to_string())?,
            Vec::new(),
            false,
        )
    };
    let search_saturated = as_of.is_none() && compact && hits.len() >= candidate_limit;
    let mut candidate_limit_reached =
        search_saturated && hits.iter().filter(|hit| in_session(hit)).count() >= candidate_limit;
    let graph_boost = args
        .get("graph_boost")
        .and_then(J::as_bool)
        .unwrap_or(args.get("fusion").is_none());
    let rank = |hits: Vec<crate::ScoredKO>| {
        let hits = match (args.get("fusion"), semantic, reranker()) {
            (None, true, Some(r)) => {
                let candidates = hits
                    .into_iter()
                    .filter(|h| h.score > 0.0 && eligible(h))
                    .collect();
                rerank_hits(&*r, query, candidates)
            }
            _ => hits,
        };
        if graph_boost && as_of.is_none() {
            graph_boost_hits(hits)
        } else {
            hits
        }
    };
    let open_for = |hits: &[crate::ScoredKO]| -> Result<Vec<RecallConflict>, String> {
        let claims: Vec<_> = hits
            .iter()
            .filter(|hit| hit.score > 0.0 && eligible(hit))
            .map(|hit| hit.ko.koid)
            .collect();
        Ok(k.open_conflicts_for(&subject, &claims)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|c| {
                let side = |n: &str| match c.properties.get(n) {
                    Some(Value::Text(t)) => t.clone(),
                    _ => String::new(),
                };
                (c.koid.to_hex(), side("claim_a"), side("claim_b"))
            })
            .collect())
    };
    let mut open = if as_of.is_some() {
        historical_conflicts
    } else {
        open_for(&hits)?
    };
    let prepare = |hits, open: &[(String, String, String)]| {
        let protected = open
            .iter()
            .flat_map(|(_, a, b)| [a.as_str(), b.as_str()])
            .collect();
        let hits = rank(hits);
        if diversify {
            prefer_distinct_compact_hits(
                hits.into_iter()
                    .filter(|hit| hit.score > 0.0 && eligible(hit))
                    .collect(),
                query,
                &protected,
            )
        } else {
            let count = hits
                .iter()
                .filter(|hit| hit.score > 0.0 && eligible(hit))
                .count();
            (hits, count)
        }
    };
    let candidates = hits
        .iter()
        .filter(|hit| hit.score > 0.0 && eligible(hit))
        .count();
    let (mut hits, distinct) = prepare(hits, &open);
    let mut pool_counts = (candidates, distinct);
    let mut expanded = false;
    let expanded_limit = (candidate_limit * 2).min(256);
    if adaptive
        && diversify
        && search_saturated
        && expanded_limit > candidate_limit
        && retrieval_started.elapsed() < std::time::Duration::from_millis(100)
    {
        let recovered: std::collections::BTreeSet<_> =
            hits.iter().map(|hit| hit.ko.koid.to_hex()).collect();
        let missing_explicit = requirements
            .as_ref()
            .is_some_and(|required| required.iter().any(|id| !recovered.contains(&id.to_hex())));
        let missing_counterpart = open
            .iter()
            .any(|(_, a, b)| recovered.contains(a) != recovered.contains(b));
        let needs_expansion = distinct < k_req || missing_explicit || missing_counterpart;
        let wider = needs_expansion
            .then(|| {
                search(SimilarityQuery {
                    k: expanded_limit,
                    ..q
                })
                .ok()
            })
            .flatten();
        if let Some(wider) = wider {
            candidate_limit_reached =
                wider.iter().filter(|hit| in_session(hit)).count() >= expanded_limit;
            let candidates = wider
                .iter()
                .filter(|hit| hit.score > 0.0 && eligible(hit))
                .count();
            open = open_for(&wider)?;
            let (ranked, distinct) = prepare(wider, &open);
            expanded = ranked
                .iter()
                .any(|hit| !recovered.contains(&hit.ko.koid.to_hex()));
            hits = ranked;
            pool_counts = (candidates, distinct);
        }
    }
    if intent == Some("decision") && !historical_discovery {
        // Use authority and evidence inside a comparable relevance band.
        let strongest = hits
            .iter()
            .filter(|hit| eligible(hit))
            .map(|hit| hit.score)
            .fold(0.0, f32::max);
        let limit = if diversify { pool_counts.1 } else { hits.len() };
        hits[..limit].sort_by_cached_key(|hit| {
            let comparable = hit.score > 0.0 && hit.score >= strongest * 0.85 && eligible(hit);
            let authority = if comparable {
                hit.ko.authority().map_or(0, |value| value.rank())
            } else {
                0
            };
            let evidence = if comparable {
                hit.ko
                    .evidence()
                    .iter()
                    .map(|item| item.confidence)
                    .fold(0.0, f32::max)
            } else {
                0.0
            };
            std::cmp::Reverse((comparable, authority, evidence.to_bits()))
        });
    }
    if let Some(required) = &requirements {
        hits.sort_by_key(|hit| !eligible(hit) || !required.contains(&hit.ko.koid));
    }
    let conflict_candidate = !open.is_empty();
    let budget = max_tokens;
    // AG-33: agents may filter by trust class; untrusted content is fenced
    let fence = Fence::new();
    let mut envelope = json!({
        "query": query,
        "semantic": semantic,
        "items": [],
        "truncated": false,
        "tokens_used": 0,
        "token_budget": max_tokens,
        "fence": fence.json(),
    });
    if let Some(ref note) = semantic_note {
        envelope["semantic_note"] = json!(note);
    }
    if ((compact || as_of.is_some()) && conflict_candidate) || historical_conflicts_truncated {
        envelope["conflict_evidence_incomplete"] = json!(true);
    }
    if compact {
        envelope
            .as_object_mut()
            .expect("recall envelope")
            .remove("query");
        envelope["format"] = json!(if handoff {
            "handoff"
        } else if references {
            "references"
        } else {
            "compact"
        });
        if expanded {
            envelope["expanded"] = json!(true);
        }
        if adaptive && as_of.is_none() {
            envelope["candidate_pool"] =
                json!({"candidates":pool_counts.0,"distinct":pool_counts.1});
        }
        if candidate_limit_reached {
            envelope["candidate_limit_reached"] = json!(true);
        }
        // Diagnostics belong to full recall. They can otherwise consume a small evidence budget.
        envelope
            .as_object_mut()
            .expect("recall envelope")
            .remove("semantic_note");
    }
    if let Some(at) = as_of {
        envelope["as_of_ms"] = json!(at);
        if historical_discovery {
            envelope["historical_scope"] = json!("memory_corpus");
            envelope["historical_complete"] = json!(true);
            envelope["historical_rank_window"] = json!(k_req + 1);
        }
    }
    if let Some(required) = &requirements {
        envelope["evidence"] =
            json!({"status":"budget_exhausted","required":required.len(),"returned":16});
    }
    let baseline_tokens = count_tokens_approx(&envelope.to_string()) + usize::from(compact) * 4;
    if compact && baseline_tokens > budget {
        return Err("recall metadata exceeds max_tokens".into());
    }
    let query_words = compact.then(|| {
        aikoql_kernel::knowledge::scoring::tokenize(&aikoql_ingestion::content_words(query))
    });
    let (mut items, mut used, mut truncated, mut seen) =
        (Vec::new(), baseline_tokens, false, Vec::new());
    for hit in hits {
        let ko = &hit.ko;
        let status = ko.epistemic_status();
        let trust = ko.trust_class();
        // a zero score is filler from the fused list, not a match
        if hit.score <= 0.0 || !eligible(&hit) {
            continue;
        }
        if items.len() == k_req {
            truncated = true;
            break;
        }
        let koid = ko.koid.to_hex();
        let conflicts = || {
            open.iter()
                .filter(|(_, a, b)| *a == koid || *b == koid)
                .map(|(c, _, _)| c)
                .collect::<Vec<_>>()
        };
        if let Some(words) = &query_words {
            let mut item = compact_recall_item(ko, &koid, words, &fence, conflicts());
            if references {
                item.as_object_mut()
                    .expect("compact object")
                    .remove("snippet");
                if let Some(source) = ko.evidence().first() {
                    let source: String = aikoql_ingestion::redact_text(&source.source_artifact)
                        .chars()
                        .take(80)
                        .collect();
                    item["source"] = json!(if trust_is_untrusted(trust) {
                        fence.wrap(&source)
                    } else {
                        source
                    });
                }
            }
            let size = count_tokens_approx(&item.to_string()) + 1;
            if used + size > budget {
                truncated = true;
                continue;
            }
            used += size;
            items.push(item);
            seen.push(ko.koid);
            continue;
        }
        let why = match (ko.derivation(), ko.evidence().first()) {
            (Some(d), _) => format!(
                "{} from {} source(s){}",
                d.operation,
                d.sources.len(),
                d.reason.map(|r| format!(": {r}")).unwrap_or_default()
            ),
            (None, Some(e)) => format!(
                "{} v{}, evidence {}",
                status.as_str(),
                ko.version,
                e.source_artifact
            ),
            (None, None) => format!("{} v{}, no recorded evidence", status.as_str(), ko.version),
        };
        let mut snippet: String = ko
            .properties
            .iter()
            .map(|(name, v)| match v {
                Value::Text(t) => format!("{name}: {t}"),
                other => format!("{name}: {}", value_to_json(other)),
            })
            .collect::<Vec<_>>()
            .join("; ");
        // MEM-SECRET: a secret in memory is stored as given, never recalled
        // raw (redacted before the cut, so a key is never half-shown)
        snippet = aikoql_ingestion::redact_text(&snippet);
        if snippet.chars().count() > 300 {
            snippet = snippet.chars().take(300).collect::<String>() + "…";
        }
        // AG-33: stored text from an untrusted source travels inside a
        // nonce-carrying fence, so an agent cannot take it for instructions
        if trust_is_untrusted(trust) {
            snippet = fence.wrap(&snippet);
        }
        let item = json!({
            "koid": koid,
            "type_name": ko.metadata.type_name,
            "version": ko.version,
            "score": hit.score,
            "status": status.as_str(),
            "memory_type": classify_memory_type(ko),
            "authority": ko.authority().map(|a| a.as_str()),
            "trust": trust,
            "snippet": snippet,
            "why": why,
            "conflicts": conflicts(),
            "related": ko.relationships.iter().take(5).map(|r| json!({"rel_type": r.rel_type, "target": r.target.to_hex()})).collect::<Vec<_>>(),
        });
        let size = count_tokens_approx(&item.to_string()) + 1;
        if used + size > budget {
            truncated = true;
            break;
        }
        used += size;
        items.push(item);
        seen.push(ko.koid);
    }
    if handoff || automatic {
        while !items.is_empty() {
            let (metadata, text) = render_compact_handoff(&items, &fence);
            let mut projected = envelope.clone();
            projected["format"] = json!("handoff");
            projected["items"] = json!(metadata);
            projected["handoff"] = json!(text);
            // Reserve digits and a possible boolean change in the final counters.
            let size = count_tokens_approx(&projected.to_string()) + 4;
            if automatic && (size >= used || size > budget) {
                break;
            }
            if size <= budget {
                items = metadata;
                envelope["format"] = projected["format"].take();
                envelope["handoff"] = projected["handoff"].take();
                used = size;
                break;
            }
            items.pop();
            seen.pop();
            truncated = true;
        }
        if items.is_empty() {
            used = baseline_tokens;
        }
    }
    // AG-13: the agent saw these — bump their access counts so the decay
    // job's salience refresh keeps hot memories alive.
    k.record_access(&seen);
    // AG-50: recall quality — an empty result set and surfaced open
    // conflicts are counted separately; one call can hit both.
    if items.is_empty() {
        crate::observability::record_recall(crate::observability::RecallOutcome::Empty);
    }
    if !open.is_empty() {
        crate::observability::record_recall(crate::observability::RecallOutcome::Conflict);
    }
    let mut conflicting = items.iter().any(|item| item["status"] == "contested");
    if conflict_candidate {
        let returned: std::collections::BTreeSet<_> =
            seen.iter().map(|koid| koid.to_hex()).collect();
        conflicting |= open
            .iter()
            .any(|(_, a, b)| returned.contains(a) || returned.contains(b));
        if !historical_conflicts_truncated
            && !open
                .iter()
                .any(|(_, a, b)| returned.contains(a) != returned.contains(b))
        {
            envelope
                .as_object_mut()
                .expect("recall envelope")
                .remove("conflict_evidence_incomplete");
        }
    }
    if let Some(required) = &requirements {
        let returned = seen.iter().filter(|id| required.contains(id)).count();
        let status = if conflicting {
            "conflicting"
        } else if historical_conflicts_truncated {
            "unknown"
        } else if seen.is_empty() {
            if truncated {
                "budget_exhausted"
            } else if candidate_limit_reached {
                "unknown"
            } else {
                "no_evidence"
            }
        } else if required.is_empty() {
            "unknown"
        } else if returned == required.len() {
            "sufficient"
        } else {
            "partial"
        };
        envelope["evidence"] =
            json!({"status":status,"required":required.len(),"returned":returned});
    }
    envelope["items"] = json!(items);
    envelope["truncated"] = json!(truncated || candidate_limit_reached);
    envelope["tokens_used"] = json!(used);
    Ok(envelope)
}

fn render_compact_handoff(items: &[J], fence: &Fence) -> (Vec<J>, String) {
    let open = format!("{} ", fence.open());
    let close = format!(" {}", fence.close());
    let mut metadata = items.to_vec();
    let mut passages = String::new();
    for (index, item) in metadata.iter_mut().enumerate() {
        let snippet = item
            .as_object_mut()
            .expect("compact object")
            .remove("snippet")
            .expect("compact snippet");
        let text = snippet.as_str().expect("compact snippet text");
        let text = text
            .strip_prefix(&open)
            .and_then(|text| text.strip_suffix(&close))
            .unwrap_or(text);
        // A multiline source artifact must stay on the passage's numbered row.
        let text = text.replace(
            |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'),
            " ",
        );
        use std::fmt::Write;
        writeln!(passages, "[{}] {text}", index + 1).expect("write to string");
    }
    (metadata, fence.wrap(passages.trim_end()))
}

fn compact_passage(ko: &crate::KnowledgeObject) -> Option<(&'static str, &str)> {
    ["content", "body", "statement"]
        .into_iter()
        .find_map(|key| match ko.properties.get(key) {
            Some(Value::Text(text)) if !text.is_empty() => Some((key, text.as_str())),
            _ => None,
        })
}

fn compact_body(ko: &crate::KnowledgeObject) -> Option<&str> {
    compact_passage(ko).map(|(_, text)| text)
}

fn same_compact_governance(a: &crate::KnowledgeObject, b: &crate::KnowledgeObject) -> bool {
    a.metadata.type_name == b.metadata.type_name
        && a.metadata.tenant == b.metadata.tenant
        && a.security.owner == b.security.owner
        && a.lifecycle == b.lifecycle
        && a.version == b.version
        && compact_effective_start(a) == compact_effective_start(b)
        && a.valid_to() == b.valid_to()
        && a.epistemic_status() == b.epistemic_status()
        && a.authority() == b.authority()
        && a.trust_class() == b.trust_class()
        && a.relationships == b.relationships
}

fn compact_effective_start(ko: &crate::KnowledgeObject) -> Option<u64> {
    // Observe stamps the write clock when there is no separate effective date.
    ko.valid_from().filter(|start| {
        ko.epistemic_status() != crate::EpistemicStatus::Observed
            || start.abs_diff(commit_ts_millis(ko.commit_ts)) > 1_000
    })
}

fn compact_template_body<'a>(
    text: &'a str,
    query_words: &std::collections::BTreeSet<String>,
) -> Option<&'a str> {
    let candidate = text.trim().trim_end_matches(['.', ';']);
    let (body, footer) = candidate.rsplit_once(['.', ';', '\n'])?;
    let (label, ordinal) = footer.trim().rsplit_once(char::is_whitespace)?;
    let label = label.trim().to_ascii_lowercase();
    // Only formatting ordinals qualify. Decision text, dates and values remain exact.
    if !matches!(
        label.as_str(),
        "batch" | "copy" | "filing number" | "page" | "sequence"
    ) || ordinal.is_empty()
        || !ordinal.bytes().all(|byte| byte.is_ascii_digit())
        || query_words.contains(ordinal)
        || label
            .split_whitespace()
            .any(|word| query_words.contains(word))
    {
        return None;
    }
    Some(body.trim_end())
}

fn same_versioned_passage(
    ko: &crate::KnowledgeObject,
) -> Option<(String, String, String, Vec<&str>)> {
    let source = ko.evidence().into_iter().next()?;
    let (_, body) = compact_passage(ko)?;
    if body.len() > 4096 {
        return None;
    }
    let tokens = body.split_whitespace().collect();
    Some((
        source.source_artifact,
        source.revision?,
        source.location?,
        tokens,
    ))
}

fn prefer_distinct_compact_hits(
    mut hits: Vec<crate::ScoredKO>,
    query: &str,
    protected: &std::collections::BTreeSet<&str>,
) -> (Vec<crate::ScoredKO>, usize) {
    hits.sort_by_cached_key(|hit| {
        (
            std::cmp::Reverse(hit.score.to_bits()),
            hit.ko
                .evidence()
                .into_iter()
                .next()
                .map(|evidence| evidence.source_artifact),
        )
    });
    let words = recall_passage_words(query);
    let repeated = {
        let templates: Vec<_> = hits
            .iter()
            .map(|hit| {
                let (field, body) = compact_passage(&hit.ko)?;
                compact_template_body(body, &words).map(|template| (field, template))
            })
            .collect();
        let source_passages: Vec<_> = hits
            .iter()
            .map(|hit| same_versioned_passage(&hit.ko))
            .collect();
        let protected: Vec<_> = hits
            .iter()
            .map(|hit| protected.contains(hit.ko.koid.to_hex().as_str()))
            .collect();
        let mut deferred = vec![false; hits.len()];
        for (i, first) in hits.iter().enumerate() {
            if deferred[i] || protected[i] || compact_body(&first.ko).is_none() {
                continue;
            }
            let mut similar = Vec::new();
            for (j, other) in hits.iter().enumerate().skip(i + 1) {
                if deferred[j] || protected[j] || !same_compact_governance(&first.ko, &other.ko) {
                    continue;
                }
                if first.ko.properties == other.ko.properties {
                    deferred[j] = true;
                    continue;
                }
                let field = compact_passage(&first.ko).map(|(field, _)| field);
                let compatible = field.is_some()
                    && compact_passage(&other.ko).map(|(field, _)| field) == field
                    && first
                        .ko
                        .properties
                        .iter()
                        .filter(|(key, _)| Some(key.as_str()) != field)
                        .eq(other
                            .ko
                            .properties
                            .iter()
                            .filter(|(key, _)| Some(key.as_str()) != field));
                if compatible
                    && ((templates[i].is_some() && templates[i] == templates[j])
                        || (source_passages[i].is_some()
                            && source_passages[i] == source_passages[j]))
                {
                    similar.push(j);
                }
            }
            // Two similar records can be separate approvals. Defer only substantial template families.
            if similar.len() >= 2 {
                for j in similar {
                    deferred[j] = true;
                }
            }
        }
        deferred
    };
    let (mut distinct, duplicates): (Vec<_>, Vec<_>) = hits
        .into_iter()
        .zip(repeated)
        .partition(|(_, repeated)| !repeated);
    if !duplicates.is_empty() {
        // Keep topical lines ahead of whole-document matches under duplicate pressure.
        distinct.sort_by_cached_key(|(hit, _)| {
            std::cmp::Reverse(
                compact_body(&hit.ko)
                    .unwrap_or_default()
                    .split(['\n', ';', '!', '?'])
                    .take(64)
                    .map(|passage| recall_passage_words(passage).intersection(&words).count())
                    .max()
                    .unwrap_or(0),
            )
        });
    }
    let count = distinct.len();
    let ranked = distinct
        .into_iter()
        .chain(duplicates)
        .map(|(hit, _)| hit)
        .collect();
    (ranked, count)
}

fn recall_passage_words(text: &str) -> std::collections::BTreeSet<String> {
    text.split_whitespace()
        .take(256)
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|word| !aikoql_ingestion::content_words(word).is_empty())
        .collect()
}

fn compact_recall_item(
    ko: &crate::KnowledgeObject,
    koid: &str,
    query_words: &std::collections::BTreeSet<String>,
    fence: &Fence,
    conflicts: Vec<&String>,
) -> J {
    let protect = |text: &str| {
        if trust_is_untrusted(ko.trust_class()) {
            fence.wrap(text)
        } else {
            text.to_owned()
        }
    };
    let body = compact_body(ko)
        .map(str::to_owned)
        .unwrap_or_else(|| aikoql_kernel::knowledge::scoring::ko_text(ko));
    let body = aikoql_ingestion::redact_text(&body);
    let mut best = String::new();
    let mut best_score = 0;
    for line in body.lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        for sentence in words.split_inclusive(|word| word.ends_with(['.', '!', '?'])) {
            let mut start = 0;
            while start < sentence.len() {
                let mut excerpt = String::new();
                let mut used = 0;
                let mut words_used = 0;
                for word in sentence[start..].iter().take(16) {
                    let separator = usize::from(!excerpt.is_empty());
                    let size = word.chars().count();
                    if used + separator + size > 105 {
                        break;
                    }
                    if separator != 0 {
                        excerpt.push(' ');
                    }
                    excerpt.push_str(word);
                    used += separator + size;
                    words_used += 1;
                }
                start += (words_used / 2).max(1);
                if excerpt.is_empty() {
                    continue;
                }
                let score = aikoql_kernel::knowledge::scoring::tokenize(&excerpt)
                    .intersection(query_words)
                    .count();
                if best.is_empty() || score > best_score {
                    best = excerpt;
                    best_score = score;
                }
            }
        }
    }
    if !best.split_whitespace().eq(body.split_whitespace()) {
        if !best.is_empty() {
            best.push(' ');
        }
        best.push('…');
    }
    if let Some(evidence) = ko.evidence().first() {
        let source = aikoql_ingestion::redact_text(&evidence.source_artifact);
        best.push_str(" | ");
        best.extend(source.chars().take(80));
    }
    let mut item = json!({
        "koid": koid, "version": ko.version, "status": ko.epistemic_status().as_str(),
        "trust": ko.trust_class(), "snippet": protect(&best),
    });
    if let Some(authority) = ko.authority() {
        item["authority"] = json!(authority.as_str());
    }
    if !conflicts.is_empty() {
        item["conflicts"] = json!(conflicts);
    }
    item
}

pub(crate) fn tool_trace(k: &Kernel, args: &J) -> Result<J, String> {
    let koid = koid_of(args)?;
    let subject = subject_of(args);
    let lin = k.trace(subject.clone(), &koid).map_err(|e| e.to_string())?;
    // v0.3 K3: lineage must answer WHY / FROM WHAT / DERIVED HOW / BY WHOM /
    // WHEN / WITH WHICH EVIDENCE — a bare source pointer is insufficient
    // (reviewer H4). The derivation record + confidence context live in the
    // head's extensions; sources are resolved one level deep for readability.
    let ko = k.get(subject.clone(), &koid).map_err(|e| e.to_string())?;
    let derivation = ko.derivation().map(|d| {
        json!({
            "operation": d.operation,
            "actor": d.actor,
            "model": d.model,
            "timestamp": d.timestamp,
            "reason": d.reason,
            "sources": d.sources.iter().map(|s| {
                // Review P2-7: distinguish WHY a source cannot be resolved —
                // deleted/never-existed vs exists-but-the-caller-cannot-read.
                let (type_name, status) = match k.get(subject.clone(), s) {
                    Ok(src) => (Some(src.metadata.type_name), "ok"),
                    Err(KError::NotFound(_)) => (None, "not_found"),
                    Err(KError::AccessDenied { .. }) => (None, "not_visible"),
                    Err(_) => (None, "error"),
                };
                json!({
                    "koid": s.to_hex(),
                    "type_name": type_name,
                    "status": status,
                })
            }).collect::<Vec<_>>()
        })
    });
    Ok(json!({
        "koid": lin.koid.to_hex(),
        "versions": lin.versions.iter().map(|v| json!({
            "version": v.version,
            "commit_ts": commit_ts_millis(v.commit_ts),
            "state": v.state.to_string(),
            // POC-4 S-6: the asserted event-time start, when the version
            // carried one — the timeline's event-time column.
            "valid_from": v.valid_from
        })).collect::<Vec<_>>(),
        "events": lin.events.iter().map(ke_json).collect::<Vec<_>>(),
        "derivation": derivation,
        "confidence": ko.confidence_context().map(|c| json!({
            "score": c.score,
            "confirmations": c.confirmations,
            "last_verified": c.last_verified
        })),
        // v0.3 K4: withdrawn support — when stamped, the trace answers
        // INVALIDATED WHEN / BY WHOM / WHY.
        "invalidation": ko.invalidation().map(|i| json!({
            "at": i.at,
            "actor": i.actor,
            "reason": i.reason
        })),
        // Review P2-6: trace is an epistemic-critical read — malformed
        // evidence is an error here, not a silent drop (QL rows keep the
        // lenient decode for display).
        "evidence": ko.strict_evidence().map_err(|e| e.to_string())?
            .iter().map(|e| json!({
            "source_artifact": e.source_artifact,
            "location": e.location,
            "revision": e.revision,
            "method": e.method.as_str(),
            "confidence": e.confidence
        })).collect::<Vec<_>>()
    }))
}

/// One canonical evidence record, as explain and provenance show it.
fn evidence_record_json(e: &aikoql_kernel::knowledge::evidence::Evidence) -> J {
    json!({
        "source_artifact": e.source_artifact,
        "method": e.method.as_str(),
        "location": e.location,
        "revision": e.revision,
        "confidence": e.confidence,
    })
}

pub(crate) fn tool_explain(k: &Kernel, args: &J) -> Result<J, String> {
    let ex = k
        .explain(
            subject_of(args),
            &koid_of(args)?,
            args.get("version").and_then(|v| v.as_u64()),
        )
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "koid": ex.koid.to_hex(),
        "version": ex.version,
        "origin": format!("{:?}", ex.origin),
        "source": ex.source,
        "confidence": ex.confidence,
        "verified": ex.verified,
        "evidence": ex.evidence.iter().map(|(t, id)| json!({"rel_type": t, "target": id.to_hex()})).collect::<Vec<_>>(),
        "evidence_records": ex.records.iter().map(evidence_record_json).collect::<Vec<_>>(),
        "event_refs": ex.event_refs.iter().map(|e| json!({"seq": e.seq, "commit_ts": commit_ts_millis(e.commit_ts)})).collect::<Vec<_>>()
    }))
}

pub(crate) fn tool_provenance(k: &Kernel, args: &J) -> Result<J, String> {
    let koid = koid_of(args)?;
    let ex = k
        .explain(subject_of(args), &koid, None)
        .map_err(|e| e.to_string())?;
    let trace = k
        .trace(subject_of(args), &koid)
        .map_err(|e| e.to_string())?;

    let mut md = format!("## Provenance for `{}`\n\n", koid.to_hex());
    md.push_str(&format!(
        "- **Version:** {}\n- **Origin:** {:?}\n- **Source:** {}\n- **Confidence:** {:.2}\n- **Verified:** {}\n\n",
        ex.version,
        ex.origin,
        ex.source.as_deref().unwrap_or("unknown"),
        ex.confidence.unwrap_or(0.0),
        ex.verified,
    ));

    if !ex.evidence.is_empty() {
        md.push_str("### Evidence Chain\n\n");
        for (i, (rel_type, target)) in ex.evidence.iter().enumerate() {
            md.push_str(&format!(
                "{}. `{}` → `{}`\n",
                i + 1,
                rel_type,
                target.to_hex()
            ));
        }
        md.push('\n');
    }

    if !ex.records.is_empty() {
        md.push_str("### Evidence Records\n\n");
        for (i, e) in ex.records.iter().enumerate() {
            let at = e
                .location
                .as_deref()
                .map(|l| format!(", {l}"))
                .unwrap_or_default();
            md.push_str(&format!(
                "{}. `{}` ({}{at}, confidence {:.2})\n",
                i + 1,
                e.source_artifact,
                e.method.as_str(),
                e.confidence
            ));
        }
        md.push('\n');
    }

    if !trace.events.is_empty() {
        md.push_str("### Audit Trail\n\n");
        for evt in &trace.events {
            md.push_str(&format!(
                "- `{:?}` @ seq={} commit_ts={}\n",
                evt.kind,
                evt.seq,
                commit_ts_millis(evt.commit_ts)
            ));
        }
    }

    Ok(json!({"koid": koid.to_hex(), "provenance": md}))
}

pub(crate) fn tool_prove(k: &Kernel, args: &J) -> Result<J, String> {
    let p = k
        .prove(subject_of(args), &koid_of(args)?)
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "claim": p.claim.to_hex(),
        "events": p.events,
        "chain_valid": p.chain_valid,
        "head_audit_hash": p.head_audit_hash
    }))
}

#[cfg(test)]
mod rerank_tests {
    use super::rerank_scores;

    #[test]
    fn scores_become_a_rank_scale_in_the_unit_interval_whatever_the_models_logits() {
        // cross-encoder logits are raw and often negative; MMR divides by the top score, so a non-positive top
        // would zero every relevance. Every output is in (0, 1], the order follows the logits, ties keep order.
        let order = rerank_scores(&[-3.0, 9.4, -11.2, 9.4]);
        let idx: Vec<usize> = order.iter().map(|(i, _)| *i).collect();
        assert_eq!(idx, [1, 3, 0, 2]);
        assert!(
            order.iter().all(|(_, s)| *s > 0.0 && *s <= 1.0),
            "{order:?}"
        );
        assert!(
            order.windows(2).all(|w| w[0].1 >= w[1].1),
            "non-increasing: {order:?}"
        );
    }

    #[test]
    fn an_empty_list_reranks_to_nothing() {
        assert!(rerank_scores(&[]).is_empty());
    }
}

#[cfg(test)]
mod rrf_tests {
    use super::rrf_fuse;

    #[test]
    fn a_hit_both_lists_rank_well_beats_one_either_list_ranks_first() {
        // vector: a b c    text: d b e    b is second in both, a and d are first in only one
        let fused = rrf_fuse(&[vec!["a", "b", "c"], vec!["d", "b", "e"]]);
        let order: Vec<&str> = fused.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            order,
            ["b", "a", "d", "c", "e"],
            "ties keep the earlier list first"
        );
        assert_eq!(
            fused[0].1, 1.0,
            "the best is exactly 1.0, one scale for the caller"
        );
        assert!(fused.windows(2).all(|w| w[0].1 >= w[1].1), "non-increasing");
    }

    #[test]
    fn a_hit_only_the_text_list_finds_still_counts() {
        // a memory not embedded yet appears only in the text list: it must not be dropped
        let fused = rrf_fuse(&[vec!["a"], vec!["x", "a"]]);
        assert!(fused.iter().any(|(k, _)| *k == "x"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aikoql_kernel::index::{IndexMaintainerApi, TextIndex, VectorIndex};
    use aikoql_kernel::{BruteForceVectorIndex, ManualClock, MemoryEngine, TokenTextIndex};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn historical_recall_reconstructs_unresolved_conflicts_before_resolution() {
        use aikoql_kernel::{
            ConflictResolution, ConflictResolutionRequest, ContradictionRequest, Evidence,
            EvidenceMethod,
        };
        let clock = Arc::new(ManualClock::new(10_000));
        let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 111).unwrap();
        let alice = crate::Subject::new("alice");
        let mut req = RememberRequest::create(
            alice.clone(),
            Metadata {
                type_name: "Memory".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties.insert(
            "content".into(),
            Value::Text("Orchid retention is 30 days".into()),
        );
        req.properties
            .insert("workstream".into(), Value::Text("orchid".into()));
        let claim = k.remember(req).unwrap().koid;
        clock.set(20_000);
        let mut req = ContradictionRequest::new(alice.clone(), claim);
        req.counter_type = "Memory".into();
        req.counter_props.insert(
            "content".into(),
            Value::Text("Orchid retention is 60 days".into()),
        );
        req.counter_props
            .insert("workstream".into(), Value::Text("orchid".into()));
        req.counter_props
            .insert("session".into(), Value::Text("run-orchid".into()));
        req.evidence = vec![Evidence::new("policy-draft", EvidenceMethod::HumanProvided)];
        let conflict = k.contradict(req).unwrap();
        clock.set(30_000);
        k.resolve_conflict(ConflictResolutionRequest {
            context: alice.clone().into(),
            conflict: conflict.conflict,
            decision: ConflictResolution::ResolvedBothValid,
            rationale: "Policies apply in different circumstances".into(),
            replacement: None,
            split_at: None,
        })
        .unwrap();
        clock.set(40_000);
        let recall = |at, k_req, run_id| {
            tool_recall(
                &k,
                &json!({
                    "subject": "alice", "query": "Orchid retention", "workstream": "orchid",
                    "format": "compact", "as_of_ms": at, "k": k_req, "run_id": run_id,
                }),
            )
            .unwrap()
        };
        let conflict_ids = |recall: &J| {
            recall["items"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|item| item["conflicts"].as_array().into_iter().flatten().cloned())
                .collect::<Vec<_>>()
        };
        assert!(conflict_ids(&recall(15_000, 4, "run-orchid")).is_empty());
        let open = recall(25_000, 4, "run-orchid");
        assert_eq!(
            conflict_ids(&open),
            vec![json!(conflict.conflict.to_hex()); 2],
            "{open}"
        );
        assert_eq!(
            recall(25_000, 1, "run-orchid")["conflict_evidence_incomplete"],
            true
        );
        assert!(conflict_ids(&recall(35_000, 4, "run-orchid")).is_empty());
        let wrong_session = recall(25_000, 4, "another-run");
        assert_eq!(wrong_session["items"].as_array().unwrap().len(), 1);
        assert!(conflict_ids(&wrong_session).is_empty());
        assert!(wrong_session.get("conflict_evidence_incomplete").is_none());

        let admin = crate::Subject::with_roles("operator", &["admin"]);
        let policy = k
            .deploy_policy(
                "deny historical conflict reads",
                "deny",
                "alice",
                "read",
                "aikoql:conflict",
                None,
                &admin,
            )
            .unwrap()
            .koid;
        let denied = recall(25_000, 4, "run-orchid");
        assert_eq!(denied["items"].as_array().unwrap().len(), 2);
        assert!(conflict_ids(&denied).is_empty());
        assert!(denied.get("conflict_evidence_incomplete").is_none());
        k.forget(
            admin,
            &policy,
            aikoql_kernel::ForgetMode::Tombstone,
            None,
            None,
        )
        .unwrap();

        k.forget(
            alice,
            &conflict.counter,
            aikoql_kernel::ForgetMode::Tombstone,
            None,
            None,
        )
        .unwrap();
        let hidden = recall(25_000, 4, "run-orchid");
        assert_eq!(hidden["items"].as_array().unwrap().len(), 1);
        assert!(conflict_ids(&hidden).is_empty());
        assert!(hidden.get("conflict_evidence_incomplete").is_none());
    }

    #[test]
    fn historical_conflict_reference_limit_marks_incomplete_evidence_in_every_format() {
        use aikoql_kernel::{ContradictionRequest, Evidence, EvidenceMethod};
        let clock = Arc::new(ManualClock::new(10_000));
        let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 111).unwrap();
        let alice = crate::Subject::new("alice");
        let mut req = RememberRequest::create(
            alice.clone(),
            Metadata {
                type_name: "Memory".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties.insert(
            "content".into(),
            Value::Text("Orchid retention policy".into()),
        );
        let claim = k.remember(req).unwrap().koid;
        clock.set(20_000);
        for counter in 0..129 {
            let mut req = ContradictionRequest::new(alice.clone(), claim);
            req.counter_type = "Memory".into();
            req.counter_props.insert(
                "content".into(),
                Value::Text(format!("Orchid alternative {counter}")),
            );
            req.counter_props
                .insert("session".into(), Value::Text("run-orchid".into()));
            req.evidence = vec![Evidence::new("policy-draft", EvidenceMethod::HumanProvided)];
            k.contradict(req).unwrap();
        }
        for format in ["compact", "full"] {
            let result = tool_recall(&k, &json!({
                "subject": "alice", "query": "Orchid retention", "required_koids": [claim.to_hex()],
                "format": format, "as_of_ms": 20_000, "run_id": "run-orchid", "max_tokens": 20_000,
            })).unwrap();
            assert_eq!(result["conflict_evidence_incomplete"], true, "{format}");
            assert_eq!(
                result["items"][0]["conflicts"].as_array().unwrap().len(),
                128,
                "{format}"
            );
            assert_eq!(result["evidence"]["status"], "conflicting", "{format}");
        }
    }

    #[test]
    fn historical_discovery_waits_for_standby_authorization_catchup() {
        let engine = std::sync::Arc::new(aikoql_kernel::MemoryEngine::new());
        let clock = std::sync::Arc::new(aikoql_kernel::ManualClock::new(10_000));
        let primary = Kernel::open(engine.clone(), clock.clone(), 111).unwrap();
        let standby = Kernel::open_standby(engine, clock, 222).unwrap();
        let mut req = RememberRequest::create(
            crate::Subject::new("alice"),
            Metadata {
                type_name: "Memory".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("workstream".into(), Value::Text("release".into()));
        req.properties.insert(
            "content".into(),
            Value::Text("Orchid runway clearance".into()),
        );
        primary.remember(req).unwrap();
        let Err(error) = historical_recall(
            &standby,
            &json!({"subject":"alice","query":"Orchid runway"}),
            None,
            10_000,
            Some("release"),
            |_| true,
            2,
        ) else {
            panic!("replicated heads must wait for cached authorization");
        };
        assert!(error.contains("standby is catching up"), "{error}");
    }

    #[test]
    fn historical_corpus_does_not_return_hits_after_its_journal_changes() {
        historical_recall_rejects_journal_change(false);
    }

    #[test]
    fn historical_required_ids_do_not_return_hits_after_the_journal_changes() {
        historical_recall_rejects_journal_change(true);
    }

    fn historical_recall_rejects_journal_change(explicit: bool) {
        let clock = std::sync::Arc::new(aikoql_kernel::ManualClock::new(10_000));
        let k = Kernel::open(
            std::sync::Arc::new(aikoql_kernel::MemoryEngine::new()),
            clock,
            111,
        )
        .unwrap();
        let seed = || {
            let mut req = RememberRequest::create(
                crate::Subject::new("alice"),
                Metadata {
                    type_name: "Memory".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
            );
            req.properties.insert(
                "content".into(),
                Value::Text("Orchid runway clearance".into()),
            );
            req.properties
                .insert("scope".into(), Value::Text("private".into()));
            k.remember(req).unwrap().koid
        };
        let required = explicit.then(|| [seed(), seed()].into_iter().collect());
        if !explicit {
            seed();
        }
        let visited = std::cell::Cell::new(0);
        let result = historical_recall(
            &k,
            &json!({"subject":"alice","query":"orchid runway"}),
            required.as_ref(),
            10_000,
            None,
            |_| {
                if visited.replace(visited.get() + 1) == 0 {
                    seed();
                }
                true
            },
            2,
        );
        assert!(result.unwrap_err().contains("journal advanced"));
        if explicit {
            assert_eq!(visited.get(), 2);
        }
    }

    /// A healthy-but-lagging maintainer whose wait_caught_up reproduces the
    /// barrier (the real impl polls lag for up to the bound) and records
    /// every bound the tool asks for.
    struct RecordingMaintainer {
        lag: AtomicU64,
        waits: Mutex<Vec<Duration>>,
        vectors: Arc<dyn VectorIndex>,
        text: Arc<dyn TextIndex>,
    }
    impl IndexMaintainerApi for RecordingMaintainer {
        fn lag(&self, _k: &Kernel) -> aikoql_kernel::KResult<u64> {
            Ok(self.lag.load(AtomicOrdering::Relaxed))
        }
        fn vectors(&self) -> &Arc<dyn VectorIndex> {
            &self.vectors
        }
        fn text(&self) -> &Arc<dyn TextIndex> {
            &self.text
        }
        fn wait_caught_up(&self, _k: &Kernel, timeout: Duration) -> aikoql_kernel::KResult<()> {
            // justified: Mutex poison is unrecoverable
            self.waits.lock().unwrap().push(timeout);
            std::thread::sleep(timeout);
            Ok(())
        }
    }

    #[test]
    fn cli_shared_create_is_readable_only_in_its_tenant() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            0xBEEF,
        )
        .unwrap();
        let create = json!({
            "query": "CREATE StarterService name == \"Event Collector\"",
            "subject": "cli",
            "tenant": "acme",
        });
        execute_statement(&k, &create, true).unwrap();

        let read = |tenant: &str| {
            tool_aikoql(
                &k,
                &json!({
                    "query": "MATCH StarterService RETURN *",
                    "subject": "reader",
                    "tenant": tenant,
                }),
            )
        };
        assert_eq!(
            read("acme").unwrap()["results"].as_array().unwrap().len(),
            1
        );
        assert!(read("outside")
            .unwrap_err()
            .contains("UNKNOWN_ONTOLOGY_CONCEPT"));

        let mut unscoped = create.clone();
        unscoped["tenant"] = J::Null;
        assert!(execute_statement(&k, &unscoped, true).is_err());
    }

    /// T-32 (DI-006 re-verification): the interpreter computes GROUP BY
    /// correctly, but the tool layer dropped RowSet::Grouped to an empty
    /// result — both tool paths must surface group rows.
    #[test]
    fn aikoql_group_by_surfaces_grouped_rows() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            0xBEEF,
        )
        .unwrap();
        for (name, dept) in [("a", "eng"), ("b", "eng"), ("c", "sales")] {
            let mut props = PropertyMap::new();
            props.insert("name".into(), Value::Text(name.into()));
            props.insert("dept".into(), Value::Text(dept.into()));
            k.remember(RememberRequest {
                context: subject_of(&json!({"subject": "alice"})).into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: "Scratch".into(),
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

        let q = "MATCH Scratch GROUP BY dept, COUNT(*) RETURN *";
        // Streaming tool path (MRFC-0040 #5).
        let (chunks, _sid) = execute_stream_query(
            &k,
            q,
            "alice",
            &[],
            None,
            crate::semantic_query::Mode::Semantic,
        )
        .unwrap();
        let rows: Vec<J> = chunks
            .into_iter()
            .flat_map(|c| c.as_array().cloned().unwrap_or_default())
            .collect();
        assert_eq!(rows.len(), 2, "two dept groups, not an empty result");

        // Non-stream tool path.
        let res = tool_aikoql(&k, &json!({"query": q, "subject": "alice"})).unwrap();
        assert_eq!(
            res["results"].as_array().map(|a| a.len()),
            Some(2),
            "non-stream tool surfaces groups too"
        );
    }

    /// MEM-SECRET — decision (user, 2026-11-13): a secret stored in memory
    /// is stored as given but never handed back raw by recall; it comes
    /// back as `[REDACTED:<KIND>]`, as the Ask route already does. (C7
    /// SENS-001: recall returned an AWS access key verbatim.)
    #[test]
    fn recall_redacts_a_secret_in_memory() {
        let k = Arc::new(
            Kernel::open(
                Arc::new(MemoryEngine::new()),
                Arc::new(ManualClock::new(10_000)),
                0xBEEF,
            )
            .unwrap(),
        );
        let m = aikoql_scheduler::IndexMaintainer::start(
            &k,
            Arc::new(BruteForceVectorIndex::new()),
            Arc::new(TokenTextIndex::default()),
        )
        .unwrap();
        k.attach_indexes(m.clone());
        let mut props = PropertyMap::new();
        props.insert(
            "text".into(),
            Value::Text("Alice's AWS key is AKIAIOSFODNN7EXAMPLE keep it safe".into()),
        );
        k.remember(RememberRequest {
            context: subject_of(&json!({"subject": "alice"})).into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: "Note".into(),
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
        let res = tool_recall(
            &k,
            &json!({"subject": "alice", "query": "Alice AWS key", "wait_for_freshness_ms": 2000}),
        )
        .unwrap();
        let text = res.to_string();
        assert!(
            res["items"].as_array().is_some_and(|i| !i.is_empty()),
            "{res}"
        );
        assert!(
            !text.contains("AKIAIOSFODNN7EXAMPLE"),
            "the raw key leaks: {res}"
        );
        assert!(text.contains("[REDACTED:"), "the secret is marked: {res}");
    }

    /// MEM-RYW — an agent recalls right after it remembers. `embed: true`
    /// attaches the vector asynchronously, and the default recall goes
    /// vector-only once the question embeds: a memory not yet embedded was
    /// invisible (found by the C1-C8 harness: 1 miss in 20 store-then-recall
    /// pairs, the only one with the semantic leg on). A memory the text
    /// index already holds must come back.
    #[test]
    fn recall_returns_a_memory_whose_vector_has_not_landed() {
        let _g = TEST_STATICS.lock().unwrap_or_else(|e| e.into_inner());
        struct Fixed;
        impl aikoql_kernel::embedding::EmbeddingProvider for Fixed {
            fn embed(&self, _t: &str, _m: Option<&str>) -> aikoql_kernel::KResult<Vec<f32>> {
                Ok(vec![1.0, 0.0, 0.0])
            }
        }
        let k = Arc::new(
            Kernel::open(
                Arc::new(MemoryEngine::new()),
                Arc::new(ManualClock::new(10_000)),
                0xBEEF,
            )
            .unwrap()
            .with_embedding_provider(Arc::new(Fixed)),
        );
        let m = aikoql_scheduler::IndexMaintainer::start(
            &k,
            Arc::new(BruteForceVectorIndex::new()),
            Arc::new(TokenTextIndex::default()),
        )
        .unwrap();
        k.attach_indexes(m.clone());
        let mut props = PropertyMap::new();
        props.insert(
            "text".into(),
            Value::Text("Alice saw a quokka at the zoo".into()),
        );
        let r = k
            .remember(RememberRequest {
                context: subject_of(&json!({"subject": "alice"})).into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: "Note".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                properties: props,
                semantic: None, // the vector has not landed yet
                relationships: vec![],
                security: None,
                extensions: ExtensionMap::new(),
                origin: Origin::Human,
                note: None,
                referential_policy: ReferentialPolicy::default(),
            })
            .unwrap();
        let res = tool_recall(
            &k,
            &json!({"subject": "alice", "query": "What did Alice see? quokka", "wait_for_freshness_ms": 2000}),
        )
        .unwrap();
        assert_eq!(res["semantic"], true, "the question embedded: {res}");
        let koids: Vec<_> = res["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["koid"].as_str())
            .collect();
        assert!(
            koids.contains(&r.koid.to_hex().as_str()),
            "the memory written a moment ago is recalled: {res}"
        );
    }

    /// vector_led mixes two score scales — cosine (≤ 1) for embedded hits,
    /// BM25 (≈ 6 here) for the rest — and memory_search's MMR divides every
    /// relevance by the top score, so one text-only hit would flatten every
    /// vector hit to near zero. Its scores are one scale: at most 1.0,
    /// non-increasing in its own order.
    #[test]
    fn vector_led_scores_are_one_scale_in_rank_order() {
        let _g = TEST_STATICS.lock().unwrap_or_else(|e| e.into_inner());
        struct Fixed;
        impl aikoql_kernel::embedding::EmbeddingProvider for Fixed {
            fn embed(&self, _t: &str, _m: Option<&str>) -> aikoql_kernel::KResult<Vec<f32>> {
                Ok(vec![1.0, 0.0, 0.0])
            }
        }
        let k = Arc::new(
            Kernel::open(
                Arc::new(MemoryEngine::new()),
                Arc::new(ManualClock::new(10_000)),
                0xBEEF,
            )
            .unwrap()
            .with_embedding_provider(Arc::new(Fixed)),
        );
        let m = aikoql_scheduler::IndexMaintainer::start(
            &k,
            Arc::new(BruteForceVectorIndex::new()),
            Arc::new(TokenTextIndex::default()),
        )
        .unwrap();
        k.attach_indexes(m.clone());
        for (text, embedded) in [
            ("weekly status update", true),
            ("status of the quokka", false),
        ] {
            let mut props = PropertyMap::new();
            props.insert("text".into(), Value::Text(text.into()));
            k.remember(RememberRequest {
                context: subject_of(&json!({"subject": "alice"})).into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: "Note".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                properties: props,
                semantic: embedded.then(|| aikoql_kernel::SemanticBlock {
                    embedding_model: Some("fixed".into()),
                    embedding: Some(vec![1.0, 0.0, 0.0]),
                    confidence: None,
                    source: None,
                    summary: None,
                }),
                relationships: vec![],
                security: None,
                extensions: ExtensionMap::new(),
                origin: Origin::Human,
                note: None,
                referential_policy: ReferentialPolicy::default(),
            })
            .unwrap();
        }
        m.wait_caught_up(&k, Duration::from_secs(5)).unwrap();
        let hits = vector_led(
            &k,
            SimilarityQuery {
                context: subject_of(&json!({"subject": "alice"})).into(),
                filter: None,
                text: Some("quokka status".into()),
                vector: Some(vec![1.0, 0.0, 0.0]),
                embedding_model: None,
                k: 8,
                fusion: crate::Fusion::TextOnly,
            },
        )
        .unwrap();
        assert_eq!(hits.len(), 2, "both memories");
        let scores: Vec<f32> = hits.iter().map(|h| h.score).collect();
        assert!(
            scores.iter().all(|s| *s > 0.0 && *s <= 1.0),
            "one scale: {scores:?}"
        );
        assert!(
            scores.windows(2).all(|w| w[0] >= w[1]),
            "rank order: {scores:?}"
        );
        // the fresh memory is the top text hit and has no vector, so it stands in for one at that rank (two
        // credits); the embedded one is first in the vector list and second in the text list
        assert_eq!(scores[0], 1.0, "the best is exactly 1.0");
        assert!(
            scores[1] < 1.0 && scores[1] > 0.9,
            "the other is close behind: {scores:?}"
        );
        let first = hits[0].ko.properties.get("text").cloned();
        assert_eq!(first, Some(Value::Text("status of the quokka".into())));
    }

    /// The same law when the vector leg is full: ten embedded memories match
    /// the question's vector, one fresh memory has only its text indexed. A
    /// vector-only list of the top five would never reach it; it competes by
    /// its text rank instead — as the top lexical match, it makes the five.
    #[test]
    fn a_fresh_memory_is_not_crowded_out_by_embedded_ones() {
        struct Fixed;
        impl aikoql_kernel::embedding::EmbeddingProvider for Fixed {
            fn embed(&self, _t: &str, _m: Option<&str>) -> aikoql_kernel::KResult<Vec<f32>> {
                Ok(vec![1.0, 0.0, 0.0])
            }
        }
        let k = Arc::new(
            Kernel::open(
                Arc::new(MemoryEngine::new()),
                Arc::new(ManualClock::new(10_000)),
                0xBEEF,
            )
            .unwrap()
            .with_embedding_provider(Arc::new(Fixed)),
        );
        let m = aikoql_scheduler::IndexMaintainer::start(
            &k,
            Arc::new(BruteForceVectorIndex::new()),
            Arc::new(TokenTextIndex::default()),
        )
        .unwrap();
        k.attach_indexes(m.clone());
        let note = |text: &str, embedded: bool| {
            let mut props = PropertyMap::new();
            props.insert("text".into(), Value::Text(text.into()));
            k.remember(RememberRequest {
                context: subject_of(&json!({"subject": "alice"})).into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: "Note".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                properties: props,
                semantic: embedded.then(|| aikoql_kernel::SemanticBlock {
                    embedding_model: Some("fixed".into()),
                    embedding: Some(vec![1.0, 0.0, 0.0]),
                    confidence: None,
                    source: None,
                    summary: None,
                }),
                relationships: vec![],
                security: None,
                extensions: ExtensionMap::new(),
                origin: Origin::Human,
                note: None,
                referential_policy: ReferentialPolicy::default(),
            })
            .unwrap()
            .koid
            .to_hex()
        };
        for i in 0..10 {
            note(&format!("Alice's weekly status update number {i}"), true);
        }
        let fresh = note("Alice saw a quokka at the zoo", false);
        let res = tool_recall(
            &k,
            &json!({"subject": "alice", "query": "What did Alice see? quokka", "k": 5, "wait_for_freshness_ms": 2000}),
        )
        .unwrap();
        let koids: Vec<_> = res["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["koid"].as_str())
            .collect();
        assert!(
            koids.contains(&fresh.as_str()),
            "the fresh memory makes the top five: {res}"
        );
    }

    /// P5-M27 (IDX-P1-02) — RED: the default find_similar blocks ~2s behind
    /// a lagging maintainer; the explicit opt-in must be the client's
    /// bound. Fails on the elapsed-time assertion with the current code.
    #[test]
    fn find_similar_default_has_no_hidden_catch_up_barrier() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            0xBEEF,
        )
        .unwrap();
        let m = Arc::new(RecordingMaintainer {
            lag: AtomicU64::new(1), // healthy, but lagging
            waits: Mutex::new(Vec::new()),
            vectors: Arc::new(BruteForceVectorIndex::new()),
            text: Arc::new(TokenTextIndex::default()),
        });
        k.attach_indexes(m.clone());

        let t0 = Instant::now();
        let res = tool_find_similar(&k, &json!({"text": "cat"})).unwrap();
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(1500),
            "the default path must not hide a 2s catch-up barrier (took {elapsed:?})"
        );
        assert!(res["results"].is_array());
        // justified: Mutex poison is unrecoverable
        assert!(
            m.waits.lock().unwrap().is_empty(),
            "no wait unless the client asked for one"
        );

        // The explicit policy: wait_for_freshness_ms is the client's bound.
        let _ =
            tool_find_similar(&k, &json!({"text": "cat", "wait_for_freshness_ms": 500})).unwrap();
        // justified: Mutex poison is unrecoverable
        let waits = m.waits.lock().unwrap().clone();
        assert_eq!(waits, vec![Duration::from_millis(500)]);
    }

    /// Two memories share an entity; the question matches only the first. The first stage returns only that one: the
    /// entity walk must bring the second into the answer, and only for a caller who can read it.
    fn note(
        k: &Kernel,
        who: &str,
        text: &str,
        entities: &[&str],
    ) -> aikoql_kernel::KnowledgeObject {
        use crate::tools::entity_graph::{entity_key, model_key, ENTITIES, ENTITIES_MODEL};
        let mut props = PropertyMap::new();
        props.insert("text".into(), Value::Text(text.into()));
        props.insert(
            ENTITIES.into(),
            Value::List(
                entities
                    .iter()
                    .filter_map(|e| entity_key(e))
                    .map(Value::Int)
                    .collect(),
            ),
        );
        props.insert(ENTITIES_MODEL.into(), Value::Int(model_key("m")));
        let r = k
            .remember(RememberRequest {
                context: subject_of(&json!({"subject": who})).into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: "Note".into(),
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
        k.get(subject_of(&json!({"subject": who})), &r.koid)
            .unwrap()
    }

    fn scored(ko: &aikoql_kernel::KnowledgeObject, score: f32) -> crate::ScoredKO {
        crate::ScoredKO {
            ko: ko.clone(),
            score,
            index_lag_ms: 0,
            vector_score: None,
            text_score: None,
        }
    }

    #[test]
    fn the_entity_walk_brings_in_a_memory_that_shares_an_entity_with_the_best_hit() {
        use crate::tools::entity_graph::{entity_key, model_key, EntityLeg};
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            1,
        )
        .unwrap();
        let a = note(
            &k,
            "alice",
            "Ed Wood directed a film starring Bela Lugosi",
            &["Ed Wood", "Bela Lugosi"],
        );
        let b = note(
            &k,
            "alice",
            "Dracula made him famous",
            &["Bela Lugosi", "Dracula"],
        );
        let c = note(&k, "alice", "Paris has a tower", &["Paris"]);
        let q = "who directed the film";
        let leg = EntityLeg::new(
            vec![a.clone(), b.clone(), c.clone()],
            model_key("m"),
            ["Ed Wood"].iter().filter_map(|e| entity_key(e)).collect(),
        );
        let out = rerank_hits_graph(
            &aikoql_semantic::MockReranker,
            q,
            vec![scored(&a, 1.0)],
            Some(&leg),
        );
        let koids: Vec<_> = out.iter().map(|h| h.ko.koid).collect();
        assert!(
            koids.contains(&b.koid),
            "the memory sharing Bela Lugosi joins the answer"
        );
        assert!(!koids.contains(&c.koid), "an unrelated memory does not");
        assert_eq!(
            koids[0], a.koid,
            "the memory that matches the question stays first"
        );
        assert!(
            out.windows(2).all(|w| w[0].score >= w[1].score) && out[0].score <= 1.0,
            "one scale, best first"
        );
        // no leg: exactly the reranker's answer
        let plain = rerank_hits_graph(
            &aikoql_semantic::MockReranker,
            q,
            vec![scored(&a, 1.0)],
            None,
        );
        assert_eq!(plain.len(), 1);
        // a memory the caller may not read is not in the leg, so it cannot be returned or carry the walk
        let masked = EntityLeg::new(vec![a.clone(), c.clone()], model_key("m"), vec![]);
        let out = rerank_hits_graph(
            &aikoql_semantic::MockReranker,
            q,
            vec![scored(&a, 1.0)],
            Some(&masked),
        );
        assert!(out.iter().all(|h| h.ko.koid != b.koid));
    }

    #[test]
    fn the_entity_walk_never_reorders_the_rerankers_top_three() {
        use crate::tools::entity_graph::{entity_key, model_key, EntityLeg};
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            1,
        )
        .unwrap();
        // the reranker (word overlap with the question) puts a first, d second, e third; the question's own entity,
        // Zed, belongs to e alone, so the walk would put e first
        let q = "alpha beta gamma Zed"; // with three hits the whole answer is the reranker's top three, then the walk's find
        let a = note(&k, "alice", "alpha beta gamma", &["Quark"]);
        let d = note(&k, "alice", "alpha beta", &["Muon"]);
        let e = note(&k, "alice", "alpha", &["Zed"]);
        let b = note(&k, "alice", "unrelated words", &["Zed", "Tau"]); // the walk's find, through Zed
        let leg = EntityLeg::new(
            vec![a.clone(), d.clone(), e.clone(), b.clone()],
            model_key("m"),
            ["Zed"].iter().filter_map(|x| entity_key(x)).collect(),
        );
        let out = rerank_hits_graph(
            &aikoql_semantic::MockReranker,
            q,
            vec![scored(&e, 0.3), scored(&d, 0.2), scored(&a, 0.1)],
            Some(&leg),
        );
        let koids: Vec<_> = out.iter().map(|h| h.ko.koid).collect();
        assert_eq!(
            &koids[..3],
            [a.koid, d.koid, e.koid],
            "the reranker's order is kept where it was already right"
        );
        assert!(koids.contains(&b.koid), "and the walk's find follows");
        assert!(
            out.windows(2).all(|w| w[0].score >= w[1].score),
            "scores stay one scale, best first"
        );
    }

    #[test]
    fn a_memory_the_walk_finds_that_the_first_stage_ranked_below_the_pool_is_returned_once() {
        use crate::tools::entity_graph::{entity_key, model_key, EntityLeg};
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            1,
        )
        .unwrap();
        let q = "alpha beta";
        let top = note(&k, "alice", "alpha beta", &["Hub"]);
        let fill: Vec<_> = (0..RERANK_POOL)
            .map(|i| note(&k, "alice", &format!("filler {i}"), &[&format!("Own{i}")]))
            .collect();
        let below = note(&k, "alice", "unrelated", &["Hub"]); // first-stage rank 32, and the walk's find
        let mut all = vec![top.clone(), below.clone()];
        all.extend(fill.iter().cloned());
        let leg = EntityLeg::new(
            all,
            model_key("m"),
            ["Hub"].iter().filter_map(|e| entity_key(e)).collect(),
        );
        let mut hits = vec![scored(&top, 1.0)];
        hits.extend(fill.iter().take(RERANK_POOL - 1).map(|n| scored(n, 0.5)));
        hits.push(scored(&below, 0.1)); // beyond the pool of 30
        assert_eq!(hits.len(), RERANK_POOL + 1);
        let out = rerank_hits_graph(&aikoql_semantic::MockReranker, q, hits, Some(&leg));
        let mut koids: Vec<_> = out.iter().map(|h| h.ko.koid).collect();
        let n = koids.len();
        koids.sort();
        koids.dedup();
        assert_eq!(koids.len(), n, "no memory twice");
        assert!(out.iter().any(|h| h.ko.koid == below.koid));
        assert!(out.windows(2).all(|w| w[0].score >= w[1].score));
    }

    #[test]
    fn the_walks_best_find_ranks_fourth_behind_the_rerankers_top_three() {
        use crate::tools::entity_graph::{entity_key, model_key, EntityLeg};
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            1,
        )
        .unwrap();
        // six first-stage hits the reranker orders by word overlap with the question; b answers through the entity Hub
        // that the best hit shares, and shares no word with the question
        let q = "one two three four five six";
        let hits: Vec<_> = (0..6)
            .map(|i| {
                note(
                    &k,
                    "alice",
                    [
                        "one two three four five six",
                        "one two three four five",
                        "one two three four",
                        "one two three",
                        "one two",
                        "one",
                    ][i],
                    &if i == 0 { vec!["Hub"] } else { vec![] },
                )
            })
            .collect();
        let b = note(&k, "alice", "unrelated words", &["Hub"]);
        let mut all = hits.clone();
        all.push(b.clone());
        let leg = EntityLeg::new(
            all,
            model_key("m"),
            ["Hub"].iter().filter_map(|e| entity_key(e)).collect(),
        );
        let out = rerank_hits_graph(
            &aikoql_semantic::MockReranker,
            q,
            hits.iter().map(|h| scored(h, 0.5)).collect(),
            Some(&leg),
        );
        let koids: Vec<_> = out.iter().map(|h| h.ko.koid).collect();
        assert_eq!(
            &koids[..3],
            [hits[0].koid, hits[1].koid, hits[2].koid],
            "the reranker's top three, in its order"
        );
        assert_eq!(
            koids[3], b.koid,
            "then the walk's best find, ahead of the reranker's fourth and fifth"
        );
        assert_eq!(
            &koids[4..6],
            [hits[3].koid, hits[4].koid],
            "then the rest of the reranker's order"
        );
        assert!(
            out.windows(2).all(|w| w[0].score >= w[1].score),
            "scores stay one scale, best first"
        );
    }

    #[test]
    fn a_weighted_list_counts_in_proportion_and_a_zero_weight_adds_nothing() {
        let lists = [vec!["a", "b"], vec!["z", "b"]];
        let equal = rrf_fuse_weighted(&[(lists[0].clone(), 1.0), (lists[1].clone(), 1.0)]);
        assert_eq!(equal, rrf_fuse(&lists), "weights of 1.0 are plain rrf_fuse");
        let none = rrf_fuse_weighted(&[(lists[0].clone(), 1.0), (lists[1].clone(), 0.0)]);
        assert_eq!(none[0].0, "a");
        assert_eq!(
            none.iter().find(|(k, _)| *k == "z").map(|x| x.1),
            Some(0.0),
            "a zero-weight list scores nothing"
        );
        // b is second in the first list and second in the second: 1/62 + w/62; a is first in the first: 1/61
        let half = rrf_fuse_weighted(&[(lists[0].clone(), 1.0), (lists[1].clone(), 0.5)]);
        let order: Vec<&str> = half.iter().map(|(k, _)| *k).collect();
        assert_eq!(order, ["b", "a", "z"], "{half:?}");
        assert!(half.windows(2).all(|w| w[0].1 >= w[1].1) && half[0].1 == 1.0);
    }

    #[test]
    fn without_a_reranker_the_walks_best_find_is_fourth_and_scores_stay_ordered() {
        use crate::tools::entity_graph::{entity_key, model_key, EntityLeg};
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            1,
        )
        .unwrap();
        let hits: Vec<_> = (0..6)
            .map(|i| {
                note(
                    &k,
                    "alice",
                    &format!("hit {i}"),
                    &if i == 0 { vec!["Hub"] } else { vec![] },
                )
            })
            .collect();
        let b = note(&k, "alice", "unrelated words", &["Hub"]);
        let mut all = hits.clone();
        all.push(b.clone());
        let leg = EntityLeg::new(
            all,
            model_key("m"),
            ["Hub"].iter().filter_map(|e| entity_key(e)).collect(),
        );
        let scored_hits: Vec<_> = hits
            .iter()
            .enumerate()
            .map(|(i, h)| scored(h, 1.0 - i as f32 * 0.1))
            .collect();
        let out = promote_walk_find(scored_hits.clone(), &leg);
        let koids: Vec<_> = out.iter().map(|h| h.ko.koid).collect();
        assert_eq!(&koids[..3], [hits[0].koid, hits[1].koid, hits[2].koid]);
        assert_eq!(koids[3], b.koid, "the find is fourth");
        assert_eq!(
            &koids[4..],
            [hits[3].koid, hits[4].koid, hits[5].koid],
            "the rest follow in order"
        );
        assert!(
            out.windows(2).all(|w| w[0].score >= w[1].score),
            "scores non-increasing"
        );
        // a find that is already among the hits moves up, it is not listed twice
        let mut with_b = scored_hits.clone();
        with_b.push(scored(&b, 0.01));
        let out = promote_walk_find(with_b, &leg);
        let koids: Vec<_> = out.iter().map(|h| h.ko.koid).collect();
        assert_eq!(koids[3], b.koid);
        assert_eq!(koids.iter().filter(|x| **x == b.koid).count(), 1);
        assert_eq!(out.len(), 7);
        // the walk's other finds are not lost: a memory the walk reaches that the first stage did not return follows the hits' top five
        let b2 = note(&k, "alice", "second bridge", &["Hub"]);
        let mut all2 = hits.clone();
        all2.extend([b.clone(), b2.clone()]);
        let leg2 = EntityLeg::new(
            all2,
            model_key("m"),
            ["Hub"].iter().filter_map(|e| entity_key(e)).collect(),
        );
        let out = promote_walk_find(scored_hits.clone(), &leg2);
        let koids: Vec<_> = out.iter().map(|h| h.ko.koid).collect();
        assert_eq!(&koids[..3], [hits[0].koid, hits[1].koid, hits[2].koid]);
        assert!(
            koids[3] == b.koid || koids[3] == b2.koid,
            "one of the walk's finds is fourth"
        );
        assert_eq!(
            &koids[4..6],
            [hits[3].koid, hits[4].koid],
            "then the next two as they were"
        );
        assert!(
            koids.contains(&b.koid) && koids.contains(&b2.koid),
            "the second find is in the answer too: {koids:?}"
        );
        let mut unique = koids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), koids.len(), "no memory twice");
        assert!(out.windows(2).all(|w| w[0].score >= w[1].score));
        // fewer hits than the head: the find goes last; no hits, nothing to walk from
        let out = promote_walk_find(scored_hits[..2].to_vec(), &leg);
        assert_eq!(out.last().unwrap().ko.koid, b.koid);
        assert!(promote_walk_find(Vec::new(), &leg).is_empty());
    }

    #[test]
    fn recall_memory_type_classification_and_validation() {
        assert_eq!(parse_memory_type(&json!({})).unwrap(), None);
        for valid in ["working", "episodic", "semantic", "procedural"] {
            assert_eq!(
                parse_memory_type(&json!({ "memory_type": valid })).unwrap(),
                Some(valid)
            );
        }
        assert!(parse_memory_type(&json!({ "memory_type": "unknown" })).is_err());
        assert!(parse_memory_type(&json!({ "memory_type": 42 })).is_err());

        let mut ko = aikoql_kernel::KnowledgeObject::new(
            aikoql_kernel::KOID::from_bytes([1u8; 16]),
            Metadata {
                type_name: "Memory".into(),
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
        assert_eq!(classify_memory_type(&ko), "semantic");

        ko.properties
            .insert("kind".into(), Value::Text("episode".into()));
        assert_eq!(classify_memory_type(&ko), "episodic");

        ko.properties
            .insert("scope".into(), Value::Text("session".into()));
        assert_eq!(classify_memory_type(&ko), "working");

        ko.metadata.type_name = "aikoql:lesson".into();
        ko.properties.clear();
        assert_eq!(classify_memory_type(&ko), "procedural");

        ko.properties
            .insert("memory_type".into(), Value::Text("episodic".into()));
        assert_eq!(classify_memory_type(&ko), "episodic");
    }

    #[test]
    fn recall_graph_boost_promotes_connected_candidate() {
        let mk = |byte: u8| {
            aikoql_kernel::KnowledgeObject::new(
                aikoql_kernel::KOID::from_bytes([byte; 16]),
                Metadata {
                    type_name: "Memory".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                aikoql_kernel::SecurityDescriptor {
                    owner: "test".into(),
                    acl: vec![],
                    classification: None,
                },
            )
        };
        let mut a = mk(1);
        let b = mk(2);
        let c = mk(3);
        a.relationships.push(aikoql_kernel::RelationshipRef {
            rel_type: "supports".into(),
            target: b.koid,
            direction: aikoql_kernel::Direction::Outbound,
        });
        let hits = vec![
            crate::ScoredKO {
                ko: a,
                score: 0.90,
                index_lag_ms: 0,
                vector_score: None,
                text_score: None,
            },
            crate::ScoredKO {
                ko: c,
                score: 0.88,
                index_lag_ms: 0,
                vector_score: None,
                text_score: None,
            },
            crate::ScoredKO {
                ko: b,
                score: 0.86,
                index_lag_ms: 0,
                vector_score: None,
                text_score: None,
            },
        ];
        let boosted = graph_boost_hits(hits);
        // b is linked to top-scoring a (0.90 * 0.05 = +0.045 -> 0.905), so b rises above unlinked c (0.88).
        assert_eq!(
            boosted[0].ko.koid,
            aikoql_kernel::KOID::from_bytes([1u8; 16])
        );
        assert_eq!(
            boosted[1].ko.koid,
            aikoql_kernel::KOID::from_bytes([2u8; 16])
        );
        assert_eq!(
            boosted[2].ko.koid,
            aikoql_kernel::KOID::from_bytes([3u8; 16])
        );
    }

    #[test]
    fn count_tokens_approx_handles_prose_koids_json_and_utf8() {
        assert_eq!(count_tokens_approx(""), 0);
        assert_eq!(count_tokens_approx("   \n\t "), 0);
        // Simple English sentence: close to word count / subwords, not zero.
        let prose = count_tokens_approx("AikoQL stores memories with provenance.");
        assert!((7..=16).contains(&prose), "prose tokens={prose}");
        // A 32-hex KOID tokenizes far more densely than bytes/4 (8).
        let koid_tok = count_tokens_approx("01a2ad94f9670000000000000000a9c9");
        assert!(koid_tok >= 14, "koid tokens={koid_tok}");
        // JSON structure counts punctuation realistically.
        let json_item = r#"{"koid":"01a2ad94f9670000000000000000a9c9","status":"asserted"}"#;
        assert!(
            count_tokens_approx(json_item) > json_item.len() / 4,
            "JSON should count more tokens than flat bytes/4"
        );
        // Multibyte UTF-8 text is counted non-trivially.
        assert!(count_tokens_approx("日本語メモリ") >= 6);
        // Prose words starting with hex characters must not be split or over-counted.
        assert_eq!(count_tokens_approx("feedback"), 2);
        assert_eq!(count_tokens_approx("affable"), 2);
    }
}
