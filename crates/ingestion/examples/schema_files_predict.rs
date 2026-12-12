//! Read schema files (OpenAPI `.json`, GraphQL `.graphql`, Rust `.rs`) and write what the product finds
//! in them, as JSON lines for the benchmark to score: every entity, property and term, and every merge
//! suggestion between two files as a synonym.
//!
//!   cargo run -p aikoql-ingestion --example schema_files_predict -- FILE... > PRED.jsonl

use aikoql_ingestion::{
    graphql_metadata, normalize_term, openapi_metadata, rust_metadata, suggest_merges,
    ConnectorMetadata, SourceInput,
};
use serde_json::json;
use std::collections::BTreeSet;

fn main() {
    let mut files: Vec<(String, ConnectorMetadata)> = Vec::new();
    for path in std::env::args().skip(1) {
        let name = std::path::Path::new(&path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&path)
            .to_string();
        let src = std::fs::read_to_string(&path).unwrap_or_else(|e| fail(&path, &e.to_string()));
        let read = match path.rsplit('.').next() {
            Some("json") => openapi_metadata(&name, &src),
            Some("graphql") => graphql_metadata(&name, &src),
            Some("rs") => rust_metadata(&name, &src),
            _ => Err("not a .json, .graphql or .rs file".into()),
        };
        files.push((name, read.unwrap_or_else(|e| fail(&path, &e))));
    }
    for (input, meta) in &files {
        let mut names = BTreeSet::new();
        for c in &meta.containers {
            println!(
                "{}",
                json!({"input": input, "kind": "entity", "entity": c.name})
            );
            names.insert(c.name.as_str());
            for f in &c.fields {
                println!(
                    "{}",
                    json!({"input": input, "kind": "property", "entity": c.name, "property": f.name})
                );
                names.insert(f.name.as_str());
            }
        }
        for n in names {
            let term = normalize_term(n).text;
            println!(
                "{}",
                json!({"input": input, "kind": "term", "name": n, "term": term})
            );
        }
    }
    let sources: Vec<SourceInput> = files
        .iter()
        .map(|(name, meta)| SourceInput {
            name,
            kind: &meta.connector_type,
            meta,
            admit: &aikoql_ingestion::NO_ADMIT,
        })
        .collect();
    for m in suggest_merges(&sources) {
        let (Some((fa, a)), Some((fb, b))) = (split(&files, &m.a), split(&files, &m.b)) else {
            continue;
        };
        println!(
            "{}",
            json!({"input": format!("{fa}|{fb}"), "kind": "synonym", "a": a, "b": b, "confidence": m.confidence})
        );
    }
}

/// `"<file>.<container>"` back into its file and container; file names hold dots, so match the files.
fn split<'a>(files: &'a [(String, ConnectorMetadata)], r: &'a str) -> Option<(&'a str, &'a str)> {
    files
        .iter()
        .filter_map(|(f, _)| Some((f.as_str(), r.strip_prefix(f.as_str())?.strip_prefix('.')?)))
        .max_by_key(|(f, _)| f.len())
}

fn fail(path: &str, why: &str) -> ! {
    eprintln!("{path}: {why}");
    std::process::exit(1);
}
