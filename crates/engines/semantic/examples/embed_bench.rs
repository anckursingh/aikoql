//! Benchmark scalar `embed()` vs batched `embed_batch()` on local Candle CPU inference.
//!
//! Usage:
//!   cargo run --release -p aikoql-semantic --example embed_bench -- [TURNS] [OUT_JSON]
//!
//! Downloads `sentence-transformers/all-MiniLM-L6-v2` into the HuggingFace cache on first run.

#[cfg(feature = "embedding-candle")]
fn main() {
    use aikoql_kernel::EmbeddingProvider;
    use aikoql_semantic::CandleEmbedding;
    use std::time::Instant;

    let args: Vec<String> = std::env::args().collect();
    let n_turns: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(128);
    let out_path = args.get(2).cloned();

    let templates = [
        "Active sprint goal: finish Niche 1 benchmarks.",
        "User prefers concise bullet points and clickable file links in every response.",
        "2026-12-25: Approved agentic-memory-strategy.md confirming both local Candle and external OpenAI/Gemini embeddings for Phase 1 benchmarking.",
        "AikoQL stores Knowledge Objects in the aikoql-v2 LSM engine with HNSW vector search, Tantivy BM25 lexical search, graph traversal, and hash-chained audit logs.",
        "When attempting to fix Windows CI CRLF test failure in helm_chart.rs, normalizing line endings to LF before multiline YAML assertion resolved the failure (32/32 checks green).",
        "Security invariant: untrusted web or tool content is tagged with a trust class and wrapped in per-response nonce fences during recall to prevent prompt injection.",
        "Contradiction detected between session A (default port 8080) and session B (default port 9090); kernel created a Conflict KO instead of silently overwriting.",
        "Historical query: MATCH Memory AS_OF \"2020-01-01\" LIMIT 20 RETURN * returned zero rows while live head state returned 17 memories.",
    ];

    let corpus: Vec<String> = (0..n_turns)
        .map(|i| {
            let base = templates[i % templates.len()];
            format!("[turn {i}] {base}")
        })
        .collect();
    let refs: Vec<&str> = corpus.iter().map(String::as_str).collect();

    let dev = aikoql_semantic::device::select(aikoql_semantic::device::DevicePref::Auto)
        .expect("select device");
    let device_name = aikoql_semantic::device::name(&dev);
    aikoql_semantic::device::set_current(dev);

    let t_load = Instant::now();
    let provider = CandleEmbedding::new().expect("load CandleEmbedding (all-MiniLM-L6-v2)");
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
    let model_id = provider.identity();

    // Warm-up (excludes first-call allocator/kernel initialization).
    let warmup = provider.embed(refs[0], None).expect("warmup scalar");
    let dim = warmup.len();
    let _ = provider
        .embed_batch(&refs[..4.min(refs.len())], None)
        .expect("warmup batch");

    let cos = |a: &[f32], b: &[f32]| -> f64 {
        let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
        for (&x, &y) in a.iter().zip(b.iter()) {
            let (xf, yf) = (x as f64, y as f64);
            dot += xf * yf;
            na += xf * xf;
            nb += yf * yf;
        }
        dot / (na.sqrt() * nb.sqrt()).max(1e-12)
    };

    // Baseline: scalar embed() one text per forward pass.
    let t_scalar = Instant::now();
    let scalar_vecs: Vec<Vec<f32>> = refs
        .iter()
        .map(|t| provider.embed(t, None).expect("scalar embed"))
        .collect();
    let scalar_ms = t_scalar.elapsed().as_secs_f64() * 1000.0;
    let scalar_ms_per_turn = scalar_ms / n_turns as f64;
    let scalar_tps = n_turns as f64 / (scalar_ms / 1000.0);

    let mut batch_results = Vec::new();
    for bs in [8usize, 16, 32, 64] {
        let t_b = Instant::now();
        let mut batch_vecs: Vec<Vec<f32>> = Vec::with_capacity(n_turns);
        for chunk in refs.chunks(bs) {
            let out = provider.embed_batch(chunk, None).expect("embed_batch");
            assert_eq!(out.len(), chunk.len());
            batch_vecs.extend(out);
        }
        let batch_ms = t_b.elapsed().as_secs_f64() * 1000.0;
        let ms_per_turn = batch_ms / n_turns as f64;
        let tps = n_turns as f64 / (batch_ms / 1000.0);
        let speedup = scalar_ms / batch_ms;

        let mut min_cos = 1.0f64;
        let mut sum_cos = 0.0f64;
        for (s, b) in scalar_vecs.iter().zip(batch_vecs.iter()) {
            let c = cos(s, b);
            min_cos = min_cos.min(c);
            sum_cos += c;
        }
        let mean_cos = sum_cos / n_turns as f64;

        batch_results.push(serde_json::json!({
            "batch_size": bs,
            "total_ms": (batch_ms * 100.0).round() / 100.0,
            "ms_per_turn": (ms_per_turn * 100.0).round() / 100.0,
            "turns_per_sec": (tps * 100.0).round() / 100.0,
            "speedup_vs_scalar": (speedup * 100.0).round() / 100.0,
            "min_cosine_vs_scalar": (min_cos * 1_000_000.0).round() / 1_000_000.0,
            "mean_cosine_vs_scalar": (mean_cos * 1_000_000.0).round() / 1_000_000.0,
            "projected_115k_turns_min": ((115_000.0 * ms_per_turn / 60_000.0) * 10.0).round() / 10.0,
        }));
    }

    let report = serde_json::json!({
        "model_id": model_id,
        "dimension": dim,
        "device": device_name,
        "turns": n_turns,
        "load_ms": (load_ms * 100.0).round() / 100.0,
        "scalar": {
            "total_ms": (scalar_ms * 100.0).round() / 100.0,
            "ms_per_turn": (scalar_ms_per_turn * 100.0).round() / 100.0,
            "turns_per_sec": (scalar_tps * 100.0).round() / 100.0,
            "projected_115k_turns_min": ((115_000.0 * scalar_ms_per_turn / 60_000.0) * 10.0).round() / 10.0,
        },
        "batched": batch_results,
    });

    let pretty = serde_json::to_string_pretty(&report).expect("serialize report");
    println!("{pretty}");
    if let Some(p) = out_path {
        std::fs::write(&p, format!("{pretty}\n")).expect("write out_path");
    }
}

#[cfg(not(feature = "embedding-candle"))]
fn main() {
    eprintln!("embed_bench requires --features embedding-candle");
}
