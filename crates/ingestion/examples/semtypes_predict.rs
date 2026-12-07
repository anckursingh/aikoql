//! Predict a semantic type for each column of a benchmark sample, as label lines the benchmark scores.
//!
//!   cargo run -p aikoql-ingestion --example semtypes_predict -- SAMPLE.json SPLIT [--names-only]

use aikoql_ingestion::{detect_semantic_types, Column};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [path, split, rest @ ..] = args.as_slice() else {
        eprintln!("usage: semtypes_predict SAMPLE.json SPLIT [--names-only]");
        std::process::exit(2);
    };
    let names_only = rest.iter().any(|a| a == "--names-only");
    let text = std::fs::read_to_string(path).expect("read the sample");
    let sample: serde_json::Value = serde_json::from_str(&text).expect("the sample is JSON");
    for c in sample[split.as_str()]
        .as_array()
        .expect("the split is a list")
    {
        let s = |k: &str| c[k].as_str().unwrap_or_default();
        let values: Vec<&str> = if names_only {
            Vec::new()
        } else {
            c["values"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
                .collect()
        };
        let col = Column {
            name: s("column"),
            declared: c["declared"].as_str(),
            is_key: false,
            non_null: c["non_null"].as_u64(),
            distinct: c["distinct"].as_u64(),
            values: &values,
        };
        let label = detect_semantic_types(&col)
            .first()
            .map_or("none".to_string(), |t| t.semantic_type.as_str().to_string());
        let line = serde_json::json!({"dataset": s("dataset"), "db": s("db"), "table": s("table"), "column": s("column"), "label": label});
        println!("{line}");
    }
}
