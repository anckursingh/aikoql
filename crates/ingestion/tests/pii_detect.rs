//! Personal-data candidates: classes read from a column's values or, when values cannot be read, from its
//! name alone. A candidate is a classification for review, never a value and never a reason to read more.

use aikoql_ingestion::{detect_pii, PiiBasis as B, PiiClass as P};

fn classes(name: &str, values: Option<&[&str]>) -> Vec<(P, B)> {
    detect_pii(name, values)
        .into_iter()
        .map(|c| (c.class, c.basis))
        .collect()
}

#[test]
fn values_name_the_class_when_they_show_it() {
    let cases: &[(&[&str], P)] = &[
        (&["a@b.co", "x.y@mail.example.org"], P::Email),
        (&["+1 555 123 4567", "(555) 123-4567"], P::Phone),
        (&["10 Downing Street", "221B Baker St"], P::Address),
        (&["192.168.1.10", "10.0.0.1", "2001:db8::1"], P::IpAddress),
        (
            &["4111 1111 1111 1111", "5500-0000-0000-0004"],
            P::PaymentCard,
        ),
        (&["078-05-1120", "219-09-9999"], P::GovernmentId),
    ];
    for (values, want) in cases {
        assert!(
            classes("v", Some(values)).contains(&(want.clone(), B::Values)),
            "{values:?} -> {:?}",
            classes("v", Some(values))
        );
    }
}

#[test]
fn look_alikes_are_not_personal_data() {
    // sixteen digits that fail the card checksum are an id
    assert!(classes("v", Some(&["4111111111111112", "1234567812345678"])).is_empty());
    // a version number is not an IP address
    assert!(classes("v", Some(&["1.2.3", "10.4.1"])).is_empty());
    // a product code shaped like nothing personal
    assert!(classes("sku", Some(&["AB-1234", "CD-5678"])).is_empty());
    // a name column of products is not a person's name
    assert!(classes("product_name", Some(&["Widget", "Gadget"])).is_empty());
}

#[test]
fn names_alone_mark_columns_whose_values_were_never_read() {
    for (name, want) in [
        ("first_name", P::PersonName),
        ("LastName", P::PersonName),
        ("surname", P::PersonName),
        ("customer_name", P::PersonName),
        ("date_of_birth", P::DateOfBirth),
        ("dob", P::DateOfBirth),
        ("birthdate", P::DateOfBirth),
        ("ssn", P::GovernmentId),
        ("passport_no", P::GovernmentId),
        ("national_id", P::GovernmentId),
        ("credit_card_number", P::PaymentCard),
        ("ip_address", P::IpAddress),
        ("email", P::Email),
        ("phone", P::Phone),
        ("home_address", P::Address),
    ] {
        assert_eq!(classes(name, None), [(want, B::Name)], "{name}");
    }
    for name in [
        "name",
        "product_name",
        "team_name",
        "id",
        "notes",
        "amount",
        "created_at",
        "birth_city",
    ] {
        assert!(classes(name, None).is_empty(), "{name}");
    }
}

#[test]
fn a_name_and_values_that_agree_give_one_candidate_on_the_values() {
    assert_eq!(
        classes("email", Some(&["a@b.co", "c@d.io"])),
        [(P::Email, B::Values)]
    );
    // values that contradict the name: the name still marks the column, since a mixed column can hold both
    assert_eq!(
        classes("email", Some(&["n/a", "none"])),
        [(P::Email, B::Name)]
    );
}

#[test]
fn candidates_hold_no_value() {
    let c = detect_pii("card", Some(&["4111 1111 1111 1111"]));
    let json = serde_json::to_string(&c).unwrap();
    assert!(!json.contains("4111"), "{json}");
}

#[test]
fn seeded_fuzz_never_panics() {
    const ALPHABET: &[&str] = &[
        "0", "4", "9", "-", ".", ":", " ", "@", "a", "Z", "é", "😀", "::", "ff",
    ];
    for seed in 1..2000u64 {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = |n: usize| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % n as u64) as usize
        };
        let values: Vec<String> = (0..next(8))
            .map(|_| {
                (0..next(70))
                    .map(|_| ALPHABET[next(ALPHABET.len())])
                    .collect()
            })
            .collect();
        let refs: Vec<&str> = values.iter().map(String::as_str).collect();
        let name: String = (0..next(16))
            .map(|_| ALPHABET[next(ALPHABET.len())])
            .collect();
        let read = next(2) == 1;
        let found = detect_pii(&name, read.then_some(&refs[..]));
        if !read {
            assert!(found.iter().all(|c| c.basis == B::Name), "seed {seed}");
        }
        let mut seen: Vec<&P> = found.iter().map(|c| &c.class).collect();
        seen.dedup();
        assert_eq!(
            seen.len(),
            found.len(),
            "one candidate per class, seed {seed}"
        );
        let json = serde_json::to_string(&found).unwrap();
        for v in refs.iter().filter(|v| v.chars().count() >= 4) {
            assert!(!json.contains(*v), "seed {seed}: {v} in {json}");
        }
    }
}

#[test]
fn government_id_words_must_name_the_id_itself() {
    for name in [
        "national_team_id",
        "tax_rate_id",
        "national_park",
        "tax_amount",
        "MailCity",
        "cell_count",
    ] {
        assert!(
            classes(name, None).is_empty(),
            "{name}: {:?}",
            classes(name, None)
        );
    }
    for name in ["national_id", "tax_id", "NationalID"] {
        assert_eq!(classes(name, None), [(P::GovernmentId, B::Name)], "{name}");
    }
}
