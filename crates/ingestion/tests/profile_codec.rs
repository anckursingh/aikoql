//! Field profiles keep their stored form: a profile written before the new statistics existed decodes and
//! re-encodes byte for byte, the new statistics never move a schema's fingerprint, and every statistic
//! survives a round trip.

use aikoql_ingestion::{
    discover_connector_schema, ContainerInfo, ContainerProfile, FieldProfile, PiiBasis,
    PiiCandidate, PiiClass, ProfileBudget, Provenance, SemanticType, TypeCandidate, Unknown,
    ValueCount,
};
use std::collections::BTreeMap;

const FIXTURES: &[&str] = &["people", "GoldenPerson"];

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/profile-v1/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

#[test]
fn profiles_written_before_the_new_statistics_reencode_byte_for_byte() {
    for name in FIXTURES {
        let raw = fixture(name);
        let c: ContainerInfo = serde_json::from_str(&raw).unwrap();
        assert!(
            c.profile.is_none(),
            "{name}: an old container has no profile coverage"
        );
        assert!(c
            .fields
            .iter()
            .all(|f| f.profile.as_ref().is_some_and(|p| p.method.is_none()
                && p.distinct.is_none()
                && p.unknown.is_empty())));
        assert_eq!(serde_json::to_string(&c).unwrap(), raw, "{name}");
    }
}

/// Every new statistic set, on every field.
fn full(p: &FieldProfile, seed: u64) -> FieldProfile {
    FieldProfile {
        method: Some(format!("first_rows/{seed}")),
        distinct: Some(seed * 3 + 1),
        uniqueness: Some((seed % 100) as f64 / 100.0),
        min: Some(format!("min{seed}")),
        max: Some(format!("max{seed}")),
        quantiles: Some(vec![format!("q{seed}"), format!("q{}", seed + 1)]),
        top_k: Some(vec![ValueCount {
            value: format!("v{seed}"),
            count: seed,
        }]),
        patterns: Some(vec![ValueCount {
            value: "Aa9".repeat((seed % 3 + 1) as usize),
            count: seed + 2,
        }]),
        outliers: Some(seed % 5),
        unknown: BTreeMap::from([("quantiles".to_string(), Unknown::Privacy)]),
        semantic_types: Some(vec![TypeCandidate {
            semantic_type: SemanticType::ALL[(seed % SemanticType::ALL.len() as u64) as usize]
                .clone(),
            matched: seed,
            of: seed + 1,
            detector: "values".into(),
            version: "1".into(),
        }]),
        pii: Some(vec![PiiCandidate {
            class: PiiClass::Email,
            basis: PiiBasis::Name,
            detector: "names".into(),
            version: "1".into(),
        }]),
        ..p.clone()
    }
}

#[test]
fn new_statistics_do_not_change_the_fingerprint() {
    let mut meta = discover_connector_schema(
        "mongodb",
        "db",
        &[(
            "people",
            &[
                ("_id", "String", true, false, true),
                ("age", "Int", false, false, true),
            ][..],
        )],
        &[],
    );
    for f in &mut meta.containers[0].fields {
        f.provenance = Provenance::Observed;
        f.profile = Some(FieldProfile {
            types: vec![f.data_type.clone()],
            presence_ratio: Some(1.0),
            null_ratio: Some(0.0),
            samples: 40,
            ..Default::default()
        });
    }
    let before = meta.fingerprint();
    for seed in 0..16 {
        let mut m = meta.clone();
        for f in &mut m.containers[0].fields {
            f.profile = Some(full(f.profile.as_ref().unwrap(), seed));
        }
        m.containers[0].profile = Some(ContainerProfile {
            method: "first_rows".into(),
            rows_read: seed,
            bytes_read: Some(seed * 100),
            budget: ProfileBudget {
                rows: 100,
                bytes: 1 << 20,
                ms: 5_000,
            },
            exhausted: seed.is_multiple_of(2).then(|| "rows".to_string()),
            capabilities: vec!["distinct".into(), "patterns".into()],
            unprofiled: BTreeMap::from([("secret".to_string(), Unknown::Excluded)]),
            pii: BTreeMap::from([(
                "secret".to_string(),
                vec![PiiCandidate {
                    class: PiiClass::GovernmentId,
                    basis: PiiBasis::Name,
                    detector: "name".into(),
                    version: "1".into(),
                }],
            )]),
        });
        assert_eq!(m.fingerprint(), before, "seed {seed}");
    }
}

/// A small deterministic generator, so a failure names its seed.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn text(&mut self) -> String {
        let n = self.next() % 12;
        (0..n)
            .map(|_| char::from_u32((self.next() % 0x2FF) as u32 + 0x20).unwrap_or('?'))
            .collect()
    }
    fn maybe<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> Option<T> {
        self.next().is_multiple_of(2).then(|| f(self))
    }
}

#[test]
fn every_statistic_survives_a_round_trip() {
    let reasons = [
        Unknown::Unsupported,
        Unknown::Budget,
        Unknown::Excluded,
        Unknown::NotPermitted,
        Unknown::Privacy,
        Unknown::TooLarge,
    ];
    for seed in 1..=500u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let p = FieldProfile {
            types: (0..r.next() % 3).map(|_| r.text()).collect(),
            presence_ratio: r.maybe(|r| (r.next() % 1001) as f64 / 1000.0),
            null_ratio: r.maybe(|r| (r.next() % 1001) as f64 / 1000.0),
            samples: r.next() % 10_000,
            method: r.maybe(|r| r.text()),
            distinct: r.maybe(|r| r.next() % 10_000),
            uniqueness: r.maybe(|r| (r.next() % 1001) as f64 / 1000.0),
            min: r.maybe(|r| r.text()),
            max: r.maybe(|r| r.text()),
            quantiles: r.maybe(|r| (0..r.next() % 5).map(|_| r.text()).collect()),
            top_k: r.maybe(|r| {
                (0..r.next() % 4)
                    .map(|_| ValueCount {
                        value: r.text(),
                        count: r.next() % 99,
                    })
                    .collect()
            }),
            code_list: r.maybe(|r| (0..r.next() % 5).map(|_| r.text()).collect()),
            patterns: r.maybe(|r| {
                (0..r.next() % 4)
                    .map(|_| ValueCount {
                        value: r.text(),
                        count: r.next() % 99,
                    })
                    .collect()
            }),
            outliers: r.maybe(|r| r.next() % 50),
            unknown: (0..r.next() % 3)
                .map(|_| {
                    (
                        r.text(),
                        reasons[(r.next() % reasons.len() as u64) as usize],
                    )
                })
                .collect(),
            // a known name, or any text (a newer server's name), each read back as written
            semantic_types: r.maybe(|r| {
                (0..r.next() % 4)
                    .map(|_| TypeCandidate {
                        semantic_type: if r.next() % 3 == 0 {
                            SemanticType::parse(&r.text())
                        } else {
                            SemanticType::ALL[(r.next() % SemanticType::ALL.len() as u64) as usize]
                                .clone()
                        },
                        matched: r.next() % 99,
                        of: r.next() % 99,
                        detector: r.text(),
                        version: r.text(),
                    })
                    .collect()
            }),
            pii: r.maybe(|r| {
                (0..r.next() % 3)
                    .map(|_| PiiCandidate {
                        class: if r.next() % 3 == 0 {
                            PiiClass::parse(&r.text())
                        } else {
                            PiiClass::ALL[(r.next() % PiiClass::ALL.len() as u64) as usize].clone()
                        },
                        basis: PiiBasis::ALL[(r.next() % 2) as usize].clone(),
                        detector: r.text(),
                        version: r.text(),
                    })
                    .collect()
            }),
        };
        let back: FieldProfile = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p, "seed {seed}");
    }
}

#[test]
fn reasons_are_stable_lower_snake_case_words() {
    let words: Vec<String> = [
        Unknown::Unsupported,
        Unknown::Budget,
        Unknown::Excluded,
        Unknown::NotPermitted,
        Unknown::Privacy,
        Unknown::TooLarge,
    ]
    .iter()
    .map(|u| serde_json::to_string(u).unwrap())
    .collect();
    assert_eq!(
        words,
        [
            "\"unsupported\"",
            "\"budget\"",
            "\"excluded\"",
            "\"not_permitted\"",
            "\"privacy\"",
            "\"too_large\""
        ]
    );
}

#[test]
fn a_container_profile_without_excluded_personal_data_is_stored_as_before() {
    let plain = ContainerProfile {
        method: "first_rows".into(),
        unprofiled: BTreeMap::from([("secret".to_string(), Unknown::Excluded)]),
        ..Default::default()
    };
    let json = serde_json::to_string(&plain).unwrap();
    assert!(!json.contains("pii"), "{json}");
    let marked = ContainerProfile {
        pii: BTreeMap::from([(
            "secret".to_string(),
            vec![PiiCandidate {
                class: PiiClass::GovernmentId,
                basis: PiiBasis::Name,
                detector: "name".into(),
                version: "1".into(),
            }],
        )]),
        ..plain
    };
    let json = serde_json::to_string(&marked).unwrap();
    assert_eq!(
        serde_json::from_str::<ContainerProfile>(&json).unwrap(),
        marked
    );
}
