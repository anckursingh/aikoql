use aikoql_compiler::parser::parser::Parser;

#[test]
fn query_guide_examples_all_parse_cleanly() {
    let valid_examples = [
        "MATCH District LIMIT 25 RETURN *",
        r#"MATCH District WHERE state == "Tamil Nadu" LIMIT 50 RETURN district_code, district_name"#,
        r#"MATCH District WHERE state == "Tamil Nadu" RETURN EXPLAIN"#,
        r#"CREATE District district_code == "033", district_name == "Chennai", state == "Tamil Nadu""#,
        r#"UPDATE District "<koid>" state == "TN""#,
        r#"DELETE District "<koid>""#,
        r#"MATCH Invoice WHERE country == "USA" AND total >= 10 LIMIT 50 RETURN invoice_id, total"#,
        r#"MATCH Ticket WHERE status == "open" OR priority == "high" LIMIT 25 RETURN *"#,
        r#"MATCH Document SIMILAR TO "data retention policy" SCORE BM25 LIMIT 10 RETURN title, summary"#,
        r#"MATCH Document SIMILAR TO "district boundaries" USING EMBEDDING LIMIT 10 RETURN *"#,
        r#"MATCH Document SIMILAR TO "encryption rotation" SCORE BM25 USING EMBEDDING LIMIT 10 RETURN *"#,
        r#"MATCH Customer WHERE id == "c1" TRAVERSE placed_order DEPTH 2 LIMIT 50 RETURN *"#,
        "MATCH RestaurantInspection JOIN PlutoTaxLot ON bbl == bbl LIMIT 500 RETURN *",
        "MATCH Customer LEFT JOIN Invoice ON customer_id == customer_id LIMIT 100 RETURN *",
        "MATCH Nyc311ServiceRequest JOIN PostalArea ON zipcode == zipcode GROUP BY zipcode, COUNT(*) LIMIT 500 RETURN *",
        "MATCH Invoice GROUP BY country, COUNT(*), SUM(total) ORDER BY country ASC LIMIT 50 RETURN *",
        "MATCH Invoice ORDER BY total DESC, invoice_id ASC LIMIT 25 OFFSET 50 RETURN invoice_id, total",
        r#"MATCH Policy AS_OF "2026-06-01" LIMIT 25 RETURN *"#,
        r#"MATCH Policy AS_OF "2026-06-01T12:30:00" LIMIT 25 RETURN *"#,
        "MATCH Policy AS_OF JOURNAL 4200 LIMIT 25 RETURN *",
        r#"MATCH Policy BETWEEN "2026-01-01" AND "2026-06-01" LIMIT 50 RETURN *"#,
        "MATCH Policy HISTORICAL LIMIT 100 RETURN *",
        "MATCH Policy CHANGESET BETWEEN 1000 AND 2000 LIMIT 100 RETURN *",
        r#"MATCH Claim EPISTEMIC verified, attested LIMIT 50 RETURN *"#,
        r#"MATCH Claim SOURCE "ogd-lgd-2026-12" LIMIT 50 RETURN *"#,
        r#"MATCH Claim EPISTEMIC verified, attested SOURCE "ogd-lgd-2026-12" LIMIT 50 RETURN *"#,
        r#"INGEST "/path/to/file.json" EXTRACT TABLES EXTRACT ENTITIES BUILD RELATIONSHIPS"#,
        "// line comment\nMATCH District LIMIT 5 RETURN *",
    ];
    for q in valid_examples {
        assert!(
            Parser::new(q).parse_statement().is_ok(),
            "guide example failed to parse: {q}"
        );
    }

    // Confirm every "Wrong" example in our guide genuinely fails to parse!
    let wrong_examples = [
        "WHERE state = 'TN'",
        r#"CREATE Person { name: "Alice" }"#,
        "MATCH T RETURN * WHERE a == 1",
        "MATCH T OFFSET 20 RETURN *",
        r#"MATCH Policy AS_OF "2026-06-01T00:00:00Z" RETURN *"#,
        "MATCH T GROUP BY k, SUM(*) RETURN *",
        "-- SQL comment\nMATCH District LIMIT 5 RETURN *",
    ];
    for q in wrong_examples {
        assert!(
            Parser::new(q).parse_statement().is_err(),
            "guide 'Wrong' example unexpectedly parsed: {q}"
        );
    }
}
