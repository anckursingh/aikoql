//! Deterministic semantic-type detectors: what each family accepts, the look-alikes it must refuse, and
//! the bounds every detector keeps (order of values, values cut short, hostile input).

use aikoql_ingestion::{detect_semantic_types, name_semantic_type, Column, SemanticType as T};

fn col<'a>(name: &'a str, values: &'a [&'a str]) -> Column<'a> {
    Column {
        name,
        declared: None,
        is_key: false,
        non_null: None,
        distinct: None,
        values,
    }
}

/// The strongest value-based type, or None when no family matched.
fn top(c: &Column) -> Option<T> {
    detect_semantic_types(c)
        .into_iter()
        .find(|t| t.detector == "values")
        .map(|t| t.semantic_type)
}

/// The type a column is finally read as: values first, then its name.
fn best(c: &Column) -> Option<T> {
    detect_semantic_types(c)
        .into_iter()
        .next()
        .map(|t| t.semantic_type)
}

#[test]
fn each_family_accepts_its_own_values() {
    let cases: &[(&[&str], T)] = &[
        (
            &["a@b.co", "first.last+tag@mail.example.org", "X_Y@d-e.io"],
            T::Email,
        ),
        (
            &[
                "+1 555 123 4567",
                "(555) 123-4567",
                "555.123.4567",
                "+44 20 7946 0958",
            ],
            T::Phone,
        ),
        (
            &[
                "https://example.com/a?b=1",
                "http://x.org",
                "www.example.co.uk/path",
            ],
            T::Url,
        ),
        (&["DE", "FR", "BR", "JP"], T::Country),
        (&["Germany", "France", "United States", "Japan"], T::Country),
        (&["USD", "EUR", "JPY", "INR"], T::Currency),
        (&["$12.50", "€ 3", "£1,200.00", "10 USD"], T::Currency),
        (&["12 kg", "3.5 km", "80%", "500 ml"], T::Unit),
        (&["2021-03-04", "1999-12-31", "2020-02-29"], T::Date),
        (&["04/03/2021", "31/12/1999", "Mar 4, 2021"], T::Date),
        (
            &[
                "2021-03-04 10:00:00",
                "2021-03-04T10:00:00Z",
                "1999-12-31 23:59",
            ],
            T::Timestamp,
        ),
        (
            &[
                "123e4567-e89b-12d3-a456-426614174000",
                "{00000000-0000-0000-0000-000000000000}",
            ],
            T::Uuid,
        ),
        (&["SW1A 1AA", "EC1A 1BB", "M1 1AE"], T::PostalCode),
        (&["12345-6789", "02139-4307"], T::PostalCode),
        (
            &[
                "10 Downing Street",
                "221B Baker St",
                "1600 Pennsylvania Ave NW",
            ],
            T::Address,
        ),
        (&["true", "false", "true", "true"], T::Boolean),
        (&["Y", "N", "N"], T::Boolean),
        (&["TX", "CA", "NY", "WA"], T::Region),
        (&["Ontario", "Texas", "Bavaria"], T::Region),
    ];
    for (values, want) in cases {
        assert_eq!(top(&col("v", values)), Some(want.clone()), "{values:?}");
    }
}

#[test]
fn a_closed_set_of_repeated_words_is_an_enumeration() {
    let v: Vec<&str> = ["open", "closed", "pending"]
        .iter()
        .cycle()
        .take(30)
        .copied()
        .collect();
    assert_eq!(top(&col("v", &v)), Some(T::Enumeration));
    // the same few numbers, repeated, are amounts or counts, not categories
    let n: Vec<&str> = ["1", "2", "3"].iter().cycle().take(30).copied().collect();
    assert_ne!(top(&col("v", &n)), Some(T::Enumeration));
    // every value different: not a closed set
    let all: Vec<String> = (0..30).map(|i| format!("word{i}x")).collect();
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    assert_ne!(top(&col("v", &all)), Some(T::Enumeration));
}

#[test]
fn look_alikes_are_refused() {
    // plain digits: an id, an amount, a phone and a ZIP all look alike; values alone decide none of them
    for v in [
        &["1234567", "7654321", "5550199"][..],
        &["12345", "54321", "90210"],
        &["20210304", "19991231"],
    ] {
        let t = top(&col("v", v));
        assert!(
            !matches!(t, Some(T::Phone | T::PostalCode | T::Date)),
            "{v:?} -> {t:?}"
        );
    }
    // upper-case two-letter codes are countries, not the unit symbols they spell in lower case
    assert_eq!(top(&col("v", &["CM", "KM", "ML", "MM"])), Some(T::Country));
    assert_eq!(top(&col("v", &["kg", "cm", "ml"])), Some(T::Unit));
    // a social security number is not a phone number
    assert_ne!(
        top(&col("v", &["078-05-1120", "219-09-9999"])),
        Some(T::Phone)
    );
    // decimals and dates are not phone numbers
    assert_ne!(
        top(&col("v", &["1234567.89", "7654321.00"])),
        Some(T::Phone)
    );
    assert_ne!(
        top(&col("v", &["2021-03-04", "1999-12-31"])),
        Some(T::Phone)
    );
    // free text that holds an email is still text
    assert_ne!(
        top(&col("v", &["write to a@b.co for help", "ask x@y.org"])),
        Some(T::Email)
    );
    // an impossible date
    assert_ne!(top(&col("v", &["2021-13-45", "2021-02-30"])), Some(T::Date));
    // person names are not countries or regions, even the odd one that is a place name
    assert_eq!(
        top(&col("v", &["Jordan Smith", "Georgia Lee", "Mike Weir"])),
        None
    );
    // a 0/1 column is a boolean only when its name or type says so
    let bits: Vec<&str> = ["0", "1"].iter().cycle().take(20).copied().collect();
    assert_ne!(top(&col("v", &bits)), Some(T::Boolean));
    assert_eq!(best(&col("is_active", &bits)), Some(T::Boolean));
    // two-value words that do not mean yes and no are an enumeration, not a boolean
    let two: Vec<&str> = ["left", "right"].iter().cycle().take(20).copied().collect();
    assert_eq!(top(&col("v", &two)), Some(T::Enumeration));
}

#[test]
fn a_two_letter_code_follows_the_name_when_the_values_fit_both() {
    // IN, CA, DE, PA, GA are countries and US states alike
    let both = ["IN", "CA", "DE", "PA", "GA"];
    assert_eq!(best(&col("state", &both)), Some(T::Region));
    assert_eq!(best(&col("country_code", &both)), Some(T::Country));
    // a language column holding IN is neither
    let lang = best(&col("language", &both));
    assert!(!matches!(lang, Some(T::Country | T::Region)), "{lang:?}");
    // values only one of the two lists holds decide on their own
    assert_eq!(top(&col("v", &["IN", "FR", "BR"])), Some(T::Country));
    assert_eq!(top(&col("v", &["IN", "TX", "OH"])), Some(T::Region));
}

#[test]
fn digits_follow_the_name_or_the_key() {
    assert_eq!(
        best(&col("zip", &["12345", "54321", "90210"])),
        Some(T::PostalCode)
    );
    assert_eq!(
        best(&col("phone", &["5550199123", "5550199456"])),
        Some(T::Phone)
    );
    assert_eq!(
        best(&col("birth_date", &["20210304", "19991231"])),
        Some(T::Date)
    );
    let key = Column {
        name: "x",
        declared: Some("INTEGER"),
        is_key: true,
        non_null: None,
        distinct: None,
        values: &["1", "2", "3"],
    };
    assert_eq!(best(&key), Some(T::Identifier));
    assert_eq!(
        best(&col("customer_id", &["17", "4", "17"])),
        Some(T::Identifier)
    );
    // an amount is not an identifier because it is unique
    assert_ne!(
        best(&col("salary", &["1200", "1300", "1450"])),
        Some(T::Identifier)
    );
}

#[test]
fn names_alone_give_a_type_for_columns_never_read() {
    for (name, want) in [
        ("email", Some(T::Email)),
        ("contactEmail", Some(T::Email)),
        ("PhoneNumber", Some(T::Phone)),
        ("home_page_url", Some(T::Url)),
        ("CountryCode", Some(T::Country)),
        ("zip_code", Some(T::PostalCode)),
        ("created_at", Some(T::Timestamp)),
        ("date_of_birth", Some(T::Date)),
        ("order_id", Some(T::Identifier)),
        ("is_deleted", Some(T::Boolean)),
        ("status", Some(T::Enumeration)),
        ("notes", None),
        ("name", None),
        ("valid", None),
    ] {
        assert_eq!(name_semantic_type(name), want, "{name}");
    }
}

#[test]
fn counts_are_of_the_values_tried_and_dirty_values_lower_them() {
    let mut v = vec!["a@b.co"; 9];
    v.push("not an email");
    let c = detect_semantic_types(&col("v", &v));
    let email = c
        .iter()
        .find(|t| t.semantic_type == T::Email)
        .expect("9 of 10 still match");
    assert_eq!((email.matched, email.of), (9, 10));
    assert_eq!(email.version, aikoql_ingestion::SEMANTIC_DETECTOR_VERSION);
    // mostly not emails: no candidate at all
    let mostly = ["x", "y", "z", "a@b.co"];
    assert!(detect_semantic_types(&col("v", &mostly))
        .iter()
        .all(|t| t.semantic_type != T::Email));
}

#[test]
fn no_values_and_no_name_signal_gives_no_candidate() {
    assert!(detect_semantic_types(&col("v", &[])).is_empty());
    assert!(detect_semantic_types(&col("v", &["", "  "])).is_empty());
}

#[test]
fn the_result_does_not_depend_on_value_order() {
    let mut v = vec!["DE", "FR", "BR", "JP", "a@b.co", "x", "DE", "FR"];
    let first = detect_semantic_types(&col("country", &v));
    for seed in 1..50u64 {
        let mut s = seed;
        for i in (1..v.len()).rev() {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            v.swap(i, (s % (i as u64 + 1)) as usize);
        }
        assert_eq!(
            detect_semantic_types(&col("country", &v)),
            first,
            "seed {seed}"
        );
    }
}

#[test]
fn a_value_cut_at_64_characters_is_still_judged_by_what_is_left() {
    // an address cut after its street word still reads as an address
    let cut = |s: String| s.chars().take(64).collect::<String>();
    let a =
        cut("1600 Pennsylvania Avenue Northwest, Washington, District of Columbia 20500".into());
    let b = cut(
        "10 Downing Street, Westminster, London SW1A 2AA, United Kingdom of Great Britain".into(),
    );
    assert_eq!(top(&col("v", &[a.as_str(), b.as_str()])), Some(T::Address));
    // an email cut before its domain is not an email
    let e = cut(format!("{}@example.com", "a".repeat(70)));
    assert_ne!(top(&col("v", &[e.as_str(), e.as_str()])), Some(T::Email));
}

#[test]
fn the_readings_that_win_where_two_fit() {
    // a year alone is a plain number, not a date
    assert_ne!(name_semantic_type("year"), Some(T::Date));
    assert_ne!(
        best(&col("founded_year", &["1998", "2003", "1975"])),
        Some(T::Date)
    );
    // a city alone is neither an address nor a region
    let cities = ["Leeds", "Toulouse", "Osaka", "Porto"];
    let t = best(&col("city", &cities));
    assert!(!matches!(t, Some(T::Address | T::Region)), "{t:?}");
    assert!(!matches!(
        name_semantic_type("home_town"),
        Some(T::Address | T::Region)
    ));
    // a unit named only in the column name, over bare numbers, is not a unit
    assert_ne!(best(&col("weight_kg", &["70", "82", "64"])), Some(T::Unit));
    assert_ne!(best(&col("lap_ms", &["81234", "80122"])), Some(T::Unit));
    // a nationality is a country
    assert_eq!(name_semantic_type("nationality"), Some(T::Country));
    assert_eq!(
        top(&col("v", &["Italian", "Spanish", "Canadian", "Dutch"])),
        Some(T::Country)
    );
    // a type code that is a number is an identifier; one that is letters is an enumeration
    let n: Vec<&str> = ["10", "20", "30", "40"]
        .iter()
        .cycle()
        .take(20)
        .copied()
        .collect();
    assert_eq!(best(&col("fee_band_code", &n)), Some(T::Identifier));
    let w: Vec<&str> = ["INV", "REC", "MEMO"]
        .iter()
        .cycle()
        .take(20)
        .copied()
        .collect();
    assert_eq!(best(&col("doc_type_code", &w)), Some(T::Enumeration));
}

#[test]
fn hostile_input_is_read_only_as_far_as_the_cut() {
    let huge = "9".repeat(1 << 20);
    let mixed = "a@".repeat(1 << 19);
    let parens = "(".repeat(1 << 20);
    let values = [
        huge.as_str(),
        mixed.as_str(),
        parens.as_str(),
        "\u{0}\u{202e}",
        "\u{1F600}@x.y",
    ];
    // only the first 64 characters of a value are read: a megabyte gives what its cut gives
    let cut: Vec<String> = values
        .iter()
        .map(|v| v.chars().take(64).collect())
        .collect();
    let cut: Vec<&str> = cut.iter().map(String::as_str).collect();
    assert_eq!(
        detect_semantic_types(&col("v", &values)),
        detect_semantic_types(&col("v", &cut))
    );
}

#[test]
fn seeded_fuzz_never_panics_and_counts_stay_within_the_values() {
    const ALPHABET: &[&str] = &[
        "0", "1", "9", "-", "/", ".", " ", "T", ":", "+", "@", "A", "z", "é", "😀", "(", ")", "Z",
        ",", "$", "%", "\u{202e}", "\u{0}", "{", "}", "www.", "http://", "kg", "St",
    ];
    for seed in 1..3000u64 {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = |n: usize| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % n as u64) as usize
        };
        let values: Vec<String> = (0..next(12))
            .map(|_| {
                (0..next(80))
                    .map(|_| ALPHABET[next(ALPHABET.len())])
                    .collect()
            })
            .collect();
        let refs: Vec<&str> = values.iter().map(String::as_str).collect();
        let name: String = (0..next(20))
            .map(|_| ALPHABET[next(ALPHABET.len())])
            .collect();
        let c = Column {
            name: &name,
            declared: [None, Some("BOOLEAN"), Some("TEXT")][next(3)],
            is_key: next(2) == 0,
            non_null: [None, Some(next(1000) as u64)][next(2)],
            distinct: [None, Some(next(1000) as u64)][next(2)],
            values: &refs,
        };
        for t in detect_semantic_types(&c) {
            assert!(
                t.matched <= t.of && t.of <= refs.len() as u64,
                "seed {seed}: {t:?}"
            );
        }
    }
}

#[test]
fn the_columns_counts_show_a_closed_set_its_few_distinct_values_cannot() {
    // each value listed once, as a profile's top values are, but the column repeats them thousands of times
    let sizes = ["Small", "Medium", "Large", "X-Large"];
    let counted = |n, d| Column {
        non_null: Some(n),
        distinct: Some(d),
        ..col("v", &sizes)
    };
    assert_eq!(top(&counted(4000, 4)), Some(T::Enumeration));
    // every value different: not a closed set however short the list
    assert_ne!(top(&counted(4, 4)), Some(T::Enumeration));
    // thousands of distinct numbers are ids or amounts, not categories
    let ids = Column {
        non_null: Some(24000),
        distinct: Some(2700),
        ..col("v", &["26235", "37112", "94462"])
    };
    assert_ne!(top(&ids), Some(T::Enumeration));
}

#[test]
fn the_declared_type_speaks_when_there_are_no_values() {
    for (declared, want) in [
        ("TIMESTAMP", T::Timestamp),
        ("datetime", T::Timestamp),
        ("DATE", T::Date),
        ("BOOLEAN", T::Boolean),
        ("uuid", T::Uuid),
    ] {
        let c = Column {
            declared: Some(declared),
            ..col("v", &[])
        };
        assert_eq!(best(&c), Some(want), "{declared}");
    }
    // a declared DATE holding timestamps is read by its values
    let c = Column {
        declared: Some("DATE"),
        ..col("v", &["2021-03-04 10:00:00", "2021-03-05 11:30:00"])
    };
    assert_eq!(best(&c), Some(T::Timestamp));
}

#[test]
fn names_that_reference_another_row_are_identifiers() {
    assert_eq!(name_semantic_type("country_id"), Some(T::Identifier));
    assert_eq!(name_semantic_type("CountryCode"), Some(T::Country));
    assert_eq!(name_semantic_type("aid"), Some(T::Identifier));
    assert_eq!(name_semantic_type("pid"), Some(T::Identifier));
    assert_eq!(name_semantic_type("link_to_event"), None);
    assert_eq!(name_semantic_type("paid"), None);
    assert_eq!(name_semantic_type("returned_late_yn"), Some(T::Boolean));
    assert_eq!(name_semantic_type("cell_number"), Some(T::Phone));
    // a phone number with an extension is still one
    assert_eq!(
        top(&col(
            "v",
            &["(275)939-2435x80863", "889-940-2676", "555-0100 ext 12"]
        )),
        Some(T::Phone)
    );
}

#[test]
fn a_reference_found_later_marks_the_column_a_key_once() {
    let mut c = detect_semantic_types(&col("home_player", &["26235", "37112"]));
    assert!(c.is_empty(), "{c:?}");
    aikoql_ingestion::mark_key(&mut c);
    aikoql_ingestion::mark_key(&mut c);
    assert_eq!(c.len(), 1);
    assert_eq!(
        (c[0].semantic_type.clone(), c[0].detector.as_str()),
        (T::Identifier, "key")
    );
    // values first, the name next, the key last: a specific name says more than "a key"
    let mut c = detect_semantic_types(&col("contact_email", &["a@b.co", "c@d.io"]));
    aikoql_ingestion::mark_key(&mut c);
    let order: Vec<&str> = c.iter().map(|t| t.detector.as_str()).collect();
    assert_eq!(order, ["values", "name", "key"]);
    // a reference repeats a few values of the table it points to: that makes it a key, not a closed set
    let codes = ["TR000", "TR001", "TR002"];
    let mut c = detect_semantic_types(&Column {
        non_null: Some(900),
        distinct: Some(3),
        ..col("molecule", &codes)
    });
    assert_eq!(c[0].semantic_type, T::Enumeration);
    aikoql_ingestion::mark_key(&mut c);
    assert_eq!(c[0].semantic_type, T::Identifier);
}

#[test]
fn a_key_or_an_id_name_outranks_repetition_and_a_specific_name_outranks_a_key() {
    let codes = ["TR000", "TR001", "TR002"];
    let repeated = |name| Column {
        non_null: Some(900),
        distinct: Some(3),
        ..col(name, &codes)
    };
    assert_eq!(best(&repeated("molecule_id")), Some(T::Identifier));
    assert_eq!(
        best(&Column {
            is_key: true,
            ..repeated("molecule")
        }),
        Some(T::Identifier)
    );
    // a worded type code still goes by its values
    assert_eq!(best(&repeated("molecule_type_code")), Some(T::Enumeration));
    // the key of a table of postal codes holds postal codes
    let zip = Column {
        is_key: true,
        ..col("zip_code", &["501", "544", "601"])
    };
    assert_eq!(best(&zip), Some(T::PostalCode));
}

#[test]
fn compound_names_are_read_by_what_they_name_not_by_a_word_inside() {
    // a mailing address's parts, not email
    assert_eq!(name_semantic_type("MailZip"), Some(T::PostalCode));
    assert_eq!(name_semantic_type("MailState"), Some(T::Region));
    assert_ne!(name_semantic_type("MailCity"), Some(T::Email));
    assert_eq!(name_semantic_type("email"), Some(T::Email));
    assert_eq!(name_semantic_type("contact_mail"), Some(T::Email));
    // a cell of a grid or a body, not a phone
    for n in ["cell_count", "cell_type", "CellLine"] {
        assert_ne!(name_semantic_type(n), Some(T::Phone), "{n}");
    }
    for n in ["cell", "cell_phone", "cell_number", "CellNo"] {
        assert_eq!(name_semantic_type(n), Some(T::Phone), "{n}");
    }
    // network and wallet addresses are not street addresses
    for n in [
        "mac_address",
        "wallet_address",
        "ip_address",
        "memory_address",
    ] {
        assert_ne!(name_semantic_type(n), Some(T::Address), "{n}");
    }
    assert_eq!(name_semantic_type("home_address"), Some(T::Address));
}

#[test]
fn values_are_cut_before_they_are_counted() {
    // three values, each written ten ways that differ only past the 64th character: three distinct values
    let values: Vec<Option<String>> = (0..30)
        .map(|i| {
            Some(format!(
                "status {} {}{i}",
                ["open", "closed", "held"][i % 3],
                "a".repeat(70)
            ))
        })
        .collect();
    let c = aikoql_ingestion::semantic_types_of("v", None, false, &values);
    assert_eq!(
        c.first().map(|t| t.semantic_type.clone()),
        Some(T::Enumeration),
        "{c:?}"
    );
}
