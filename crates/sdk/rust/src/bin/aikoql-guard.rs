//! `aikoql-guard` CLI — index `AGENTS.md` / ADRs, query applicable invariants,
//! and flag contradicting rules using embedded `aikoql-v2`.

use aikoql_sdk::{GuardStore, InvariantDraft};
use std::path::Path;

fn usage() -> ! {
    eprintln!(
        "Usage:\n  \
         aikoql-guard --db <path> index <file.md>...\n  \
         aikoql-guard --db <path> check <query> [--k <N>]\n  \
         aikoql-guard --db <path> conflicts [--threshold <F>]\n  \
         aikoql-guard --db <path> add --id <RULE_ID> --severity <sev> --enforcement <enf> --text <rule>"
    );
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 || args[0] != "--db" {
        usage();
    }
    let db_path = &args[1];
    let cmd = args[2].as_str();
    let rest = &args[3..];

    let store = match GuardStore::open(db_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error opening guard store at {db_path}: {e:?}");
            std::process::exit(1);
        }
    };

    match cmd {
        "index" => {
            if rest.is_empty() {
                usage();
            }
            let mut total = 0usize;
            for f in rest {
                match store.index_markdown_file(Path::new(f)).await {
                    Ok(n) => {
                        println!("indexed {n} invariants from {f}");
                        total += n;
                    }
                    Err(e) => {
                        eprintln!("error indexing {f}: {e:?}");
                        std::process::exit(1);
                    }
                }
            }
            println!("total indexed: {total}");
        }
        "check" => {
            if rest.is_empty() {
                usage();
            }
            let query = &rest[0];
            let mut k = 5usize;
            if rest.len() >= 3 && rest[1] == "--k" {
                k = rest[2].parse().unwrap_or(5);
            }
            match store.check(query, k).await {
                Ok(hits) => {
                    println!("{}", serde_json::to_string_pretty(&hits).unwrap());
                }
                Err(e) => {
                    eprintln!("check failed: {e:?}");
                    std::process::exit(1);
                }
            }
        }
        "conflicts" => {
            let mut threshold = 0.85f32;
            if rest.len() >= 2 && rest[0] == "--threshold" {
                threshold = rest[1].parse().unwrap_or(0.85);
            }
            match store.conflicts(threshold).await {
                Ok(list) => {
                    println!("{}", serde_json::to_string_pretty(&list).unwrap());
                }
                Err(e) => {
                    eprintln!("conflicts query failed: {e:?}");
                    std::process::exit(1);
                }
            }
        }
        "add" => {
            let mut rule_id = String::new();
            let mut severity = "normal".to_string();
            let mut enforcement = "note".to_string();
            let mut text = String::new();
            let mut i = 0;
            while i + 1 < rest.len() {
                match rest[i].as_str() {
                    "--id" => rule_id = rest[i + 1].clone(),
                    "--severity" => severity = rest[i + 1].clone(),
                    "--enforcement" => enforcement = rest[i + 1].clone(),
                    "--text" => text = rest[i + 1].clone(),
                    _ => {}
                }
                i += 2;
            }
            if rule_id.is_empty() || text.is_empty() {
                usage();
            }
            let draft = InvariantDraft {
                rule_id,
                section: "manual".into(),
                source_path: "cli".into(),
                severity,
                enforcement,
                text,
            };
            match store.add_rule(&draft).await {
                Ok(koid) => println!("{{\"koid\":\"{koid}\"}}"),
                Err(e) => {
                    eprintln!("add failed: {e:?}");
                    std::process::exit(1);
                }
            }
        }
        _ => usage(),
    }
}
