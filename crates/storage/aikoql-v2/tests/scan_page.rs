//! PR 11 review — scan_page (sp001–003). A metric query reads a type's
//! index page by page, so a small question over a type shared by many
//! tenants never reads the whole index first. A page must stop at its
//! limit: the observable is the engine's own decode counter
//! (read_path_stats().entries_decoded), as in scan_from.rs.
mod common;
use aikoql_kernel::storage::store::StorageEngine;
use aikoql_kernel::WriteBatch;
use aikoql_storage_v2::AikoqlStorageEngineV2;
use common::dir;

const N: usize = 20_000;

fn key(i: usize) -> Vec<u8> {
    format!("e/{i:08}").into_bytes()
}

fn seeded(tag: &str, n: usize) -> AikoqlStorageEngineV2 {
    let e = AikoqlStorageEngineV2::open(dir(tag)).unwrap();
    for chunk in (0..n).collect::<Vec<_>>().chunks(1000) {
        let mut b = WriteBatch::default();
        for &i in chunk {
            b.puts.push((key(i), vec![b'v'; 32]));
        }
        e.write_batch(&b).unwrap();
    }
    e.write_batch(&WriteBatch {
        puts: vec![(b"f/after".to_vec(), b"x".to_vec())],
        dels: vec![],
    })
    .unwrap();
    e.db().flush().unwrap();
    e
}

/// Every page of `prefix`, `limit` at a time, each page checked: no longer
/// than the limit, strictly after the cursor, full unless it is the last.
fn page_all(e: &AikoqlStorageEngineV2, prefix: &[u8], limit: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut short = false;
    loop {
        let after = out.last().map(|(k, _)| k.clone());
        let page = e.scan_page(prefix, after.as_deref(), limit).unwrap();
        if page.is_empty() {
            return out;
        }
        assert!(!short, "a short page that was not the last (limit {limit})");
        assert!(
            page.len() <= limit,
            "{} rows on a page of {limit}",
            page.len()
        );
        short = page.len() < limit;
        if let Some(a) = &after {
            assert!(page[0].0 > *a, "the cursor is exclusive");
        }
        out.extend(page);
    }
}

/// RED pre-fix: a page of 10 decoded the whole 20 000-key prefix.
#[test]
fn sp001_a_page_decodes_no_row_past_its_limit() {
    let e = seeded("sp001", N);
    for after in [None, Some(key(5_000)), Some(key(N - 20))] {
        let before = e.db().read_path_stats().entries_decoded;
        let rows = e.scan_page(b"e/", after.as_deref(), 10).unwrap();
        let decoded = e.db().read_path_stats().entries_decoded - before;
        assert_eq!(rows.len(), 10);
        let first = after.as_ref().map_or(0, |a| {
            String::from_utf8_lossy(&a[2..]).parse::<usize>().unwrap() + 1
        });
        assert_eq!(rows[0].0, key(first), "the page starts after the cursor");
        assert!(
            decoded <= 64,
            "a page of 10 after {after:?} decoded {decoded} entries of {N}"
        );
    }
}

/// Guard: paging walks exactly the scan's sequence from every layer — a
/// segment, an immutable memtable, the active memtable — with deletes in a
/// newer layer shadowing older keys at page boundaries, and runs of
/// tombstones longer than a page.
#[test]
fn sp002_paging_walks_the_scan_across_layers_and_tombstones() {
    let e = seeded("sp002", 2_000);
    // an immutable layer: overwrites, new keys, and deletes of segment keys
    e.write_batch(&WriteBatch {
        puts: vec![(key(10), b"imm".to_vec()), (key(2_500), b"imm".to_vec())],
        dels: (100..140).map(key).collect(),
    })
    .unwrap();
    e.db().rotate();
    // the active layer: tombstones on every boundary candidate, a run of
    // 300 consecutive deletes, a re-put of a key the immutable deleted
    let mut dels: Vec<Vec<u8>> = (500..800).map(key).collect();
    dels.extend([1, 2, 3, 7, 8, 63, 64, 999, 1_000, 1_999].map(key));
    e.write_batch(&WriteBatch {
        puts: vec![(key(120), b"back".to_vec()), (key(3_000), b"act".to_vec())],
        dels,
    })
    .unwrap();
    let want = e.scan(b"e/").unwrap();
    assert!(want.len() > 1_000);
    for limit in [1, 2, 3, 7, 64, 299, 1_000, 5_000] {
        assert_eq!(page_all(&e, b"e/", limit), want, "limit {limit}");
    }
    // the same walk with everything only in memtables
    let m = AikoqlStorageEngineV2::open(dir("sp002-mem")).unwrap();
    let mut b = WriteBatch::default();
    for i in 0..1_000 {
        b.puts.push((key(i), vec![b'v']));
    }
    m.write_batch(&b).unwrap();
    m.db().rotate();
    m.write_batch(&WriteBatch {
        puts: vec![(key(5), b"new".to_vec())],
        dels: (200..600).map(key).collect(),
    })
    .unwrap();
    let want = m.scan(b"e/").unwrap();
    for limit in [1, 3, 64, 399, 401, 2_000] {
        assert_eq!(page_all(&m, b"e/", limit), want, "memtables, limit {limit}");
    }
}

/// Edges: a cursor at the last key or past the prefix gives an empty page;
/// one before the prefix starts at it; one between keys starts at the next;
/// a zero limit reads nothing.
#[test]
fn sp003_page_edges() {
    let e = seeded("sp003", 100);
    assert!(e.scan_page(b"e/", Some(&key(99)), 5).unwrap().is_empty());
    assert!(e.scan_page(b"e/", Some(b"e/~"), 5).unwrap().is_empty());
    assert_eq!(e.scan_page(b"e/", Some(b"a"), 1).unwrap()[0].0, key(0));
    let mut between = key(41);
    between.push(b'x');
    assert_eq!(e.scan_page(b"e/", Some(&between), 1).unwrap()[0].0, key(42));
    assert!(e.scan_page(b"e/", None, 0).unwrap().is_empty());
    // the page never strays into the next prefix
    assert_eq!(e.scan_page(b"e/", Some(&key(97)), 10).unwrap().len(), 2);
}
