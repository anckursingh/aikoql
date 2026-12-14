//! PR 12 C6: hostile inputs never panic, never take unbounded time, and scores stay in [0, 1].

use aikoql_ingestion::identity_overlap::{overlap, ColumnSummary};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 11
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

#[test]
fn hostile_columns_never_panic_and_scores_stay_bounded() {
    let mut r = Rng(0x00A1_D0C6);
    let list = |r: &mut Rng| -> Vec<String> {
        (0..r.below(300))
            .map(|_| {
                let len = r.below(200) as usize;
                (0..len)
                    .map(|_| r.below(256) as u8 as char)
                    .collect::<String>()
            })
            .collect()
    };
    for _ in 0..20_000 {
        let a = list(&mut r);
        let b = list(&mut r);
        let ca = ColumnSummary {
            code_list: &a,
            null_ratio: f64::from_bits(r.next()),
            distinct: r.next(),
            uniqueness: Some(f64::from_bits(r.next())),
        };
        let cb = ColumnSummary {
            code_list: &b,
            null_ratio: f64::from_bits(r.next()),
            distinct: r.next(),
            uniqueness: Some(f64::from_bits(r.next())),
        };
        let o = overlap(&ca, &cb);
        assert!((0.0..=1.0).contains(&o.score), "score out of bounds: {o:?}");
        assert!(
            (0.0..=1.0).contains(&o.jaccard),
            "jaccard out of bounds: {o:?}"
        );
    }
}

#[test]
fn extreme_distinct_counts_never_panic() {
    let a = vec!["101".to_string(), "102".to_string(), "103".to_string()];
    let b = vec!["101".to_string(), "102".to_string(), "103".to_string()];
    for (da, db) in [(u64::MAX, u64::MAX), (u64::MAX, 1), (1, u64::MAX)] {
        let ca = ColumnSummary {
            code_list: &a,
            null_ratio: 0.0,
            distinct: da,
            uniqueness: Some(1.0),
        };
        let cb = ColumnSummary {
            code_list: &b,
            null_ratio: 0.0,
            distinct: db,
            uniqueness: Some(1.0),
        };
        let o = overlap(&ca, &cb);
        assert!((0.0..=1.0).contains(&o.score), "{da}/{db}: {o:?}");
    }
}
