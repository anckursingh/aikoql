//! Terms: a container or field name read as lower-case words, with only unambiguous abbreviations expanded
//! from a versioned dictionary; and Term proposals for names read through an abbreviation, never one per
//! column and never for formatting alone.

use aikoql_ingestion::proposal_adapters::{term_proposals, ProposalContext};
use aikoql_ingestion::{discover_connector_schema, normalize_term, SourceInput, TERMS_VERSION};
use aikoql_kernel::knowledge::proposal::{Basis, EvidenceKind, ProposalKind};
use aikoql_kernel::{Value, KOID};
use std::collections::BTreeMap;

#[test]
fn names_read_as_words_and_clear_abbreviations_expand() {
    for (name, want, expanded) in [
        ("customer_id", "customer id", false),
        ("CustomerID", "customer id", false),
        ("cust_id", "customer id", true),
        ("custId", "customer id", true),
        ("qty_ordered", "quantity ordered", true),
        ("emp_nm", "employee name", true),
        ("DeptNo", "department no", true),
        ("order date", "order date", false),
        ("ORDER_DATE", "order date", false),
    ] {
        let t = normalize_term(name);
        assert_eq!((t.text.as_str(), t.expanded), (want, expanded), "{name}");
    }
}

#[test]
fn ambiguous_abbreviations_stay_as_written() {
    // st: street, state or status; no: number or no; min: minimum or minute
    for name in ["st", "no", "min", "temp", "rev"] {
        let t = normalize_term(name);
        assert_eq!((t.text.as_str(), t.expanded), (name, false), "{name}");
    }
}

#[test]
fn normalizing_twice_changes_nothing_and_never_panics() {
    const ALPHABET: &[&str] = &[
        "cust", "_", "ID", "Qty", " ", "é", "😀", "9", "-", "nm", "A", "b",
    ];
    for seed in 1..2000u64 {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = |n: usize| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % n as u64) as usize
        };
        let name: String = (0..next(24))
            .map(|_| ALPHABET[next(ALPHABET.len())])
            .collect();
        let once = normalize_term(&name).text;
        assert_eq!(normalize_term(&once).text, once, "seed {seed}: {name:?}");
        assert!(
            !once.starts_with(' ') && !once.ends_with(' ') && !once.contains("  "),
            "{once:?}"
        );
    }
}

fn ctx<'a>(
    snaps: &'a BTreeMap<String, String>,
    sources: &'a [SourceInput<'a>],
) -> ProposalContext<'a> {
    ProposalContext {
        tenant: Some("acme"),
        namespace: "sources",
        run: KOID([7; 16]),
        created_at: 1_000,
        sources,
        snapshots: snaps,
    }
}

type Col = (&'static str, &'static str, bool, bool, bool);

#[test]
fn one_term_proposal_per_name_read_through_an_abbreviation() {
    let crm = discover_connector_schema(
        "postgres",
        "db",
        &[
            (
                "orders",
                &[
                    ("cust_id", "integer", false, true, false),
                    ("email", "text", false, true, false),
                ][..] as &[Col],
            ),
            (
                "customers",
                &[
                    ("customer_id", "integer", true, false, true),
                    ("email", "text", false, true, false),
                ][..],
            ),
        ],
        &[],
    );
    let shop = discover_connector_schema(
        "sqlite",
        "db",
        &[(
            "Orders",
            &[
                ("CustomerID", "integer", false, true, false),
                ("total", "numeric", false, true, false),
            ][..] as &[Col],
        )],
        &[],
    );
    let snaps: BTreeMap<String, String> = [
        ("crm".to_string(), "fp-crm".to_string()),
        ("shop".to_string(), "fp-shop".to_string()),
    ]
    .into();
    let inputs = [
        SourceInput {
            name: "crm",
            kind: "postgres",
            meta: &crm,
            admit: &aikoql_ingestion::NO_ADMIT,
        },
        SourceInput {
            name: "shop",
            kind: "sqlite",
            meta: &shop,
            admit: &aikoql_ingestion::NO_ADMIT,
        },
    ];
    let got = term_proposals(&ctx(&snaps, &inputs)).unwrap();
    let terms: Vec<String> = got
        .iter()
        .map(|p| match &p.proposal.candidate {
            Value::Map(m) => match &m["term"] {
                Value::Text(t) => t.clone(),
                v => panic!("{v:?}"),
            },
            v => panic!("{v:?}"),
        })
        .collect();
    // customer id: cust_id was read through the dictionary; orders and Orders differ only in formatting;
    // email and total: one spelling, never expanded
    assert_eq!(terms, ["customer id"]);
    let customer = &got[0];
    assert_eq!(customer.proposal.kind, ProposalKind::Term);
    assert_eq!(customer.proposal.basis, Basis::DeterministicInference);
    let Value::Map(c) = &customer.proposal.candidate else {
        panic!()
    };
    assert_eq!(
        c["spellings"],
        Value::List(
            ["CustomerID", "cust_id", "customer_id"]
                .iter()
                .map(|s| Value::Text(s.to_string()))
                .collect()
        )
    );
    assert_eq!(
        c["dictionary_version"],
        Value::Text(TERMS_VERSION.to_string())
    );
    // one naming-match evidence per place the term was seen, each pointing at its field
    assert_eq!(customer.evidence.len(), 3);
    assert!(customer
        .evidence
        .iter()
        .all(|e| e.kind == EvidenceKind::NamingMatch));
    let mut at: Vec<String> = customer
        .evidence
        .iter()
        .map(|e| {
            let r = e.source_ref.as_ref().unwrap();
            format!(
                "{}.{}.{}",
                r.source,
                r.container.as_deref().unwrap(),
                r.field.as_deref().unwrap()
            )
        })
        .collect();
    at.sort();
    assert_eq!(
        at,
        [
            "crm.customers.customer_id",
            "crm.orders.cust_id",
            "shop.Orders.CustomerID"
        ]
    );
    // the same sources in another order give the same proposals
    let swapped = [
        SourceInput {
            name: "shop",
            kind: "sqlite",
            meta: &shop,
            admit: &aikoql_ingestion::NO_ADMIT,
        },
        SourceInput {
            name: "crm",
            kind: "postgres",
            meta: &crm,
            admit: &aikoql_ingestion::NO_ADMIT,
        },
    ];
    let again = term_proposals(&ctx(&snaps, &swapped)).unwrap();
    let ids = |v: &[aikoql_ingestion::proposal_adapters::Proposed]| {
        v.iter()
            .map(|p| p.proposal.id(Some("acme")).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&got), ids(&again));
}

#[test]
fn names_that_differ_only_in_formatting_propose_nothing_unless_expanded() {
    let a = discover_connector_schema(
        "postgres",
        "db",
        &[(
            "Account",
            &[
                ("Account_ID", "integer", true, false, true),
                ("Name", "text", false, true, false),
                ("OrderDate", "date", false, true, false),
                ("Qty", "integer", false, true, false),
            ][..] as &[Col],
        )],
        &[],
    );
    let b = discover_connector_schema(
        "sqlite",
        "db",
        &[(
            "account",
            &[
                ("account_id", "integer", true, false, true),
                ("name", "text", false, true, false),
                ("order_date", "date", false, true, false),
                ("qty", "integer", false, true, false),
            ][..] as &[Col],
        )],
        &[],
    );
    let snaps: BTreeMap<String, String> = [
        ("a".to_string(), "fp-a".to_string()),
        ("b".to_string(), "fp-b".to_string()),
    ]
    .into();
    let inputs = [
        SourceInput {
            name: "a",
            kind: "postgres",
            meta: &a,
            admit: &aikoql_ingestion::NO_ADMIT,
        },
        SourceInput {
            name: "b",
            kind: "sqlite",
            meta: &b,
            admit: &aikoql_ingestion::NO_ADMIT,
        },
    ];
    let terms: Vec<Value> = term_proposals(&ctx(&snaps, &inputs))
        .unwrap()
        .iter()
        .map(|p| match &p.proposal.candidate {
            Value::Map(m) => m["term"].clone(),
            v => panic!("{v:?}"),
        })
        .collect();
    // only the abbreviation is proposed: case, separators and camel case are formatting, not a new word
    assert_eq!(terms, [Value::Text("quantity".into())]);
}

#[test]
fn a_term_seen_in_many_places_keeps_its_evidence_bounded() {
    let cols: Vec<(String, String)> = (0..300)
        .map(|i| {
            (
                format!("t{i}"),
                if i % 2 == 0 { "cust_id" } else { "CustomerID" }.to_string(),
            )
        })
        .collect();
    let tables: Vec<(&str, Vec<Col>)> = cols
        .iter()
        .map(|(t, c)| {
            let c: &'static str = if c == "cust_id" {
                "cust_id"
            } else {
                "CustomerID"
            };
            (t.as_str(), vec![(c, "integer", false, true, false)])
        })
        .collect();
    let refs: Vec<(&str, &[Col])> = tables.iter().map(|(t, c)| (*t, c.as_slice())).collect();
    let meta = discover_connector_schema("postgres", "db", &refs, &[]);
    let snaps: BTreeMap<String, String> = [("crm".to_string(), "fp".to_string())].into();
    let inputs = [SourceInput {
        name: "crm",
        kind: "postgres",
        meta: &meta,
        admit: &aikoql_ingestion::NO_ADMIT,
    }];
    let got = term_proposals(&ctx(&snaps, &inputs)).unwrap();
    let customer = got.iter().find(|p| matches!(&p.proposal.candidate, Value::Map(m) if m["term"] == Value::Text("customer id".into()))).unwrap();
    assert!(customer.evidence.len() <= 50, "{}", customer.evidence.len());
    let Value::Map(c) = &customer.proposal.candidate else {
        panic!()
    };
    assert_eq!(c["occurrences"], Value::Int(300));
}
