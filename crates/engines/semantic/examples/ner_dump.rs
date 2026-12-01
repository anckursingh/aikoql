//! Entities of a corpus from an installed entity model, for the retrieval benchmark's `--entities-file`:
//!   cargo run --release -p aikoql-semantic --example ner_dump -- MODEL_DIR corpus.json out.json
//! `corpus.json` is {"texts": [..], "questions": [..]}; the output is {"paragraphs": [[..]], "queries": [[..]]}.

#[cfg(feature = "embedding-candle")]
fn main() {
    use aikoql_semantic::{CandleEntityExtractor, EntityExtractor};
    let args: Vec<String> = std::env::args().collect();
    let [_, model, corpus, out] = &args[..] else {
        eprintln!("usage: ner_dump MODEL_DIR corpus.json out.json");
        std::process::exit(2);
    };
    let ex = CandleEntityExtractor::from_local(std::path::Path::new(model)).expect("load model");
    let c: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(corpus).expect("read corpus"))
            .expect("parse corpus");
    let run = |key: &str| -> Vec<Vec<String>> {
        c[key]
            .as_array()
            .expect(key)
            .iter()
            .map(|t| ex.extract(t.as_str().unwrap_or("")).expect("extract"))
            .collect()
    };
    let t0 = std::time::Instant::now();
    let paragraphs = run("texts");
    eprintln!(
        "{} paragraphs in {:.1}s ({:.0} ms each)",
        paragraphs.len(),
        t0.elapsed().as_secs_f32(),
        1000.0 * t0.elapsed().as_secs_f32() / paragraphs.len().max(1) as f32
    );
    let queries = run("questions");
    std::fs::write(
        out,
        serde_json::json!({"paragraphs": paragraphs, "queries": queries}).to_string(),
    )
    .expect("write");
}

#[cfg(not(feature = "embedding-candle"))]
fn main() {}
