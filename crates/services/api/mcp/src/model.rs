//! Subcommand runners extracted verbatim from cli.rs (PRR-7).
//! No behavior changes.

/// `aikoql model install [MODEL_ID]` — the ONLY code path that downloads a
/// model (PRR-3). Installs into the local store for offline runtime use.
pub(crate) fn run_model_install(models: &[&str], model_dir: Option<&str>) {
    #[cfg(feature = "embedding-candle")]
    {
        let store = crate::model_store_dir(model_dir);
        // every model is tried, so one that cannot be fetched does not hide the others; any failure is a failed install
        let mut failed = Vec::new();
        for model_id in models {
            match aikoql_semantic::provider::CandleEmbedding::install(model_id, &store) {
                Ok(dir) => println!("Installed {model_id} into {}", dir.display()),
                Err(e) => {
                    eprintln!("install of {model_id} failed: {e}");
                    failed.push(*model_id);
                }
            }
        }
        if failed.is_empty() {
            println!("The server and ingest-dir will pick them up on their next start.");
        } else {
            eprintln!("not installed: {}", failed.join(", "));
            std::process::exit(1);
        }
    }
    #[cfg(not(feature = "embedding-candle"))]
    {
        let _ = (models, model_dir);
        eprintln!("this binary was not compiled with the embedding-candle feature");
        std::process::exit(1);
    }
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let n = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
    dot / (n(a) * n(b)).max(f32::MIN_POSITIVE)
}

fn max_abs_diff(a: &[f32], b: &[f32]) -> f32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f32::max)
}

/// Indices best first.
fn order_of(v: &[f32]) -> Vec<usize> {
    let mut i: Vec<usize> = (0..v.len()).collect();
    i.sort_by(|&a, &b| v[b].total_cmp(&v[a]));
    i
}

/// `model bench [--device D] [--model-dir DIR] [--runs N]`: runs the installed models on the CPU and on the chosen device,
/// times each (median of N runs) and checks the device gives the same answers as the CPU. Exits 1 on a mismatch.
#[cfg_attr(not(feature = "embedding-candle"), allow(unused_variables))]
pub(crate) fn run_model_bench(device: &str, model_dir: Option<&str>, runs: usize) {
    #[cfg(feature = "embedding-candle")]
    {
        use aikoql_kernel::embedding::EmbeddingProvider;
        use aikoql_semantic::device::{name, select, Device, DevicePref};
        use aikoql_semantic::provider::{
            model_slug, CandleEmbedding, DEFAULT_ENTITY_MODEL_ID, DEFAULT_MODEL_ID,
            DEFAULT_RERANK_MODEL_ID,
        };
        use aikoql_semantic::{
            CandleCrossEncoder, CandleEntityExtractor, EntityExtractor, Reranker,
        };
        let gpu = device
            .parse::<DevicePref>()
            .and_then(select)
            .unwrap_or_else(|e| {
                eprintln!("{e}");
                std::process::exit(2);
            });
        let cpu = Device::Cpu;
        let (gpu_name, on_gpu) = (name(&gpu), name(&gpu) != "cpu");
        let store = crate::model_store_dir(model_dir);
        let dir = |id: &str| store.join(model_slug(id));
        let passage = "Ed Wood directed Plan 9 from Outer Space, a 1959 film starring Bela Lugosi, Tor Johnson and Vampira. \
            The film was shot in Hollywood on a tiny budget and became a cult classic decades after its release.";
        let docs: Vec<String> = (0..30)
            .map(|i| format!("{passage} Passage number {i} also mentions Paris and Dracula."))
            .collect();
        let docs: Vec<&str> = docs.iter().map(String::as_str).collect();
        let query = "Who directed Plan 9 from Outer Space?";
        let median = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        let time = |f: &dyn Fn()| {
            f(); // warm-up: kernels compile and caches fill on the first call
            median(
                (0..runs.max(1))
                    .map(|_| {
                        let t = std::time::Instant::now();
                        f();
                        t.elapsed().as_secs_f64() * 1000.0
                    })
                    .collect(),
            )
        };
        println!("models on {gpu_name} against the cpu ({runs} runs each, median)");
        let mut ok = true;
        let mut skipped = Vec::new();
        // embedder
        match (
            CandleEmbedding::from_local_on(&dir(DEFAULT_MODEL_ID), &cpu),
            CandleEmbedding::from_local_on(&dir(DEFAULT_MODEL_ID), &gpu),
        ) {
            (Ok(c), Ok(g)) => {
                let (a, b) = (
                    c.embed(passage, None).unwrap_or_default(),
                    g.embed(passage, None).unwrap_or_default(),
                );
                let cos = cosine(&a, &b);
                let (tc, tg) = (
                    time(&|| drop(c.embed(passage, None))),
                    time(&|| drop(g.embed(passage, None))),
                );
                println!("embedder   cpu {tc:8.1} ms | {gpu_name} {tg:8.1} ms | cosine to the cpu vector {cos:.5}");
                ok &= cos > 0.999;
            }
            _ => skipped.push(DEFAULT_MODEL_ID),
        }
        // reranker
        match (
            CandleCrossEncoder::from_local_on(&dir(DEFAULT_RERANK_MODEL_ID), &cpu),
            CandleCrossEncoder::from_local_on(&dir(DEFAULT_RERANK_MODEL_ID), &gpu),
        ) {
            (Ok(c), Ok(g)) => {
                let (a, b) = (
                    c.score(query, &docs).unwrap_or_default(),
                    g.score(query, &docs).unwrap_or_default(),
                );
                let same = order_of(&a) == order_of(&b) || max_abs_diff(&a, &b) < 0.05;
                let (tc, tg) = (
                    time(&|| drop(c.score(query, &docs))),
                    time(&|| drop(g.score(query, &docs))),
                );
                println!("reranker   cpu {tc:8.1} ms | {gpu_name} {tg:8.1} ms | 30 passages, largest score difference {:.4}, same ranking: {}", max_abs_diff(&a, &b), if order_of(&a) == order_of(&b) { "yes" } else { "no (within tolerance)" });
                ok &= same && a.len() == 30 && b.len() == 30;
            }
            _ => skipped.push(DEFAULT_RERANK_MODEL_ID),
        }
        // entity tagger
        match (
            CandleEntityExtractor::from_local_on(&dir(DEFAULT_ENTITY_MODEL_ID), &cpu),
            CandleEntityExtractor::from_local_on(&dir(DEFAULT_ENTITY_MODEL_ID), &gpu),
        ) {
            (Ok(c), Ok(g)) => {
                let (a, b) = (
                    c.extract(passage).unwrap_or_default(),
                    g.extract(passage).unwrap_or_default(),
                );
                let (tc, tg) = (
                    time(&|| drop(c.extract(passage))),
                    time(&|| drop(g.extract(passage))),
                );
                println!("entities   cpu {tc:8.1} ms | {gpu_name} {tg:8.1} ms | same entities: {} ({} found)", if a == b { "yes" } else { "NO" }, a.len());
                ok &= a == b && !a.is_empty();
                // a GPU that is right for one long passage can still be wrong for short texts, or when models overlap (a
                // background embedder runs beside requests in the server): check both, repeated
                let texts = [
                    "Bela Lugosi was born in Lugos, Hungary.",
                    "Paris is the capital of France.",
                    "Zoë Kravitz met 日本語 speakers in Zürich.",
                    "a",
                    passage,
                ];
                let same = |g: &CandleEntityExtractor| {
                    texts.iter().all(|t| {
                        let want = c.extract(t).unwrap_or_default();
                        (0..3).all(|_| g.extract(t).unwrap_or_default() == want)
                    })
                };
                let alone = same(&g);
                println!(
                    "tagger     {} varied texts x3 identical to the cpu: {}",
                    texts.len(),
                    if alone { "yes" } else { "NO" }
                );
                ok &= alone;
            }
            _ => skipped.push(DEFAULT_ENTITY_MODEL_ID),
        }
        // all three models at once on the GPU, as the server runs them (a background embedder beside request-path tagging and
        // reranking): every model's output is checked against the CPU's, because overlapping them corrupted results on Metal
        if on_gpu && skipped.is_empty() {
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
            use std::sync::Arc;
            let load = (
                CandleEmbedding::from_local_on(&dir(DEFAULT_MODEL_ID), &cpu),
                CandleEmbedding::from_local_on(&dir(DEFAULT_MODEL_ID), &gpu),
                CandleCrossEncoder::from_local_on(&dir(DEFAULT_RERANK_MODEL_ID), &cpu),
                CandleCrossEncoder::from_local_on(&dir(DEFAULT_RERANK_MODEL_ID), &gpu),
                CandleEntityExtractor::from_local_on(&dir(DEFAULT_ENTITY_MODEL_ID), &cpu),
                CandleEntityExtractor::from_local_on(&dir(DEFAULT_ENTITY_MODEL_ID), &gpu),
            );
            if let (Ok(ec), Ok(eg), Ok(rc), Ok(rg), Ok(tc), Ok(tg)) = load {
                let emb_ref = ec.embed(passage, None).unwrap_or_default();
                let rr_ref = rc.score(query, &docs).unwrap_or_default();
                let (eg, rg) = (Arc::new(eg), Arc::new(rg));
                let stop = Arc::new(AtomicBool::new(false));
                let (bad, n_emb, n_rr) = (
                    Arc::new(AtomicUsize::new(0)),
                    Arc::new(AtomicUsize::new(0)),
                    Arc::new(AtomicUsize::new(0)),
                );
                let t_emb = {
                    let (e, r, stop, bad, n) = (
                        eg.clone(),
                        emb_ref.clone(),
                        stop.clone(),
                        bad.clone(),
                        n_emb.clone(),
                    );
                    let text = passage.to_string();
                    std::thread::spawn(move || {
                        while !stop.load(Relaxed) {
                            match e.embed(&text, None) {
                                Ok(v) => {
                                    if cosine(&v, &r) < 0.999 {
                                        bad.fetch_add(1, Relaxed);
                                    }
                                    n.fetch_add(1, Relaxed);
                                }
                                // the GPU was busy: the caller falls back to keywords, as designed
                                Err(_) => std::thread::sleep(std::time::Duration::from_millis(1)),
                            }
                        }
                    })
                };
                let t_rr = {
                    let (m, reference, stop, bad, n) = (
                        rg.clone(),
                        rr_ref.clone(),
                        stop.clone(),
                        bad.clone(),
                        n_rr.clone(),
                    );
                    let docs: Vec<String> = docs.iter().map(|d| d.to_string()).collect();
                    std::thread::spawn(move || {
                        let docs: Vec<&str> = docs.iter().map(String::as_str).collect();
                        while !stop.load(Relaxed) {
                            match m.score(query, &docs) {
                                Ok(sc) if max_abs_diff(&sc, &reference) < 0.05 => {}
                                _ => {
                                    bad.fetch_add(1, Relaxed);
                                }
                            }
                            n.fetch_add(1, Relaxed);
                            std::thread::sleep(std::time::Duration::from_millis(3));
                            // leave the embedder a turn
                        }
                    })
                };
                let mut tagged = 0;
                for _ in 0..3 {
                    for t in [
                        passage,
                        "Bela Lugosi was born in Lugos, Hungary.",
                        "Paris is the capital of France.",
                    ] {
                        if tg.extract(t).unwrap_or_default() != tc.extract(t).unwrap_or_default() {
                            bad.fetch_add(1, Relaxed);
                        }
                        tagged += 1;
                    }
                }
                stop.store(true, Relaxed);
                drop(t_emb.join());
                drop(t_rr.join());
                let (ne, nr, nb) = (n_emb.load(Relaxed), n_rr.load(Relaxed), bad.load(Relaxed));
                println!("overlap    all three at once on {gpu_name}: {ne} embeddings, {nr} rerankings and {tagged} tagger runs checked against the cpu, {nb} mismatches");
                ok &= nb == 0 && ne > 0 && nr > 0;
            }
        }
        for id in &skipped {
            println!("{id}: not installed here, skipped (run `aikoql model install`)");
        }
        if !on_gpu {
            println!("the device is the cpu: this compared the cpu with itself (a GPU needs a build with --features cuda or metal)");
        }
        if skipped.len() == 3 {
            eprintln!(
                "no model is installed in {}: run `aikoql model install`",
                store.display()
            );
            std::process::exit(1);
        }
        if !ok {
            eprintln!("MISMATCH: the device's answers differ from the cpu's beyond tolerance");
            std::process::exit(1);
        }
        println!("ok: {gpu_name} agrees with the cpu");
    }
    #[cfg(not(feature = "embedding-candle"))]
    {
        eprintln!("this binary was not compiled with the embedding-candle feature");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_comparison_helpers_measure_what_the_bench_reports() {
        assert!((cosine(&[1.0, 0.0], &[2.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert_eq!(
            cosine(&[0.0, 0.0], &[1.0, 0.0]),
            0.0,
            "an empty vector is not similar to anything"
        );
        assert_eq!(max_abs_diff(&[1.0, 2.0, 3.0], &[1.0, 2.5, 2.9]), 0.5);
        assert_eq!(max_abs_diff(&[], &[]), 0.0);
        assert_eq!(order_of(&[0.1, 0.9, 0.5]), [1, 2, 0]);
        assert_eq!(order_of(&[1.0, 1.0]), [0, 1], "ties keep their order");
    }
}
