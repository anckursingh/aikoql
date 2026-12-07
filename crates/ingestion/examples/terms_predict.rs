//! Read `db<TAB>table<TAB>column` lines and write each column's term for the benchmark to score:
//! `db<TAB>table<TAB>column<TAB>term<TAB>expanded`.
//!
//!   cargo run -p aikoql-ingestion --example terms_predict < COLUMNS.tsv > PRED.tsv

use std::io::{BufRead, Write};

fn main() {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line.expect("read a line");
        let Some((_, column)) = line.rsplit_once('\t') else {
            continue;
        };
        let t = aikoql_ingestion::normalize_term(column);
        writeln!(out, "{line}\t{}\t{}", t.text, t.expanded).expect("write a line");
    }
}
