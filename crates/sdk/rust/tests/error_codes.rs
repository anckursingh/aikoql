//! SDK-11: every code in protocol/errors.json is exported as a public
//! `codes` constant and matches exactly (RED: the constants are missing).

use aikoql_sdk::codes;

#[test]
fn sdk012_codes_match_protocol_errors_json() {
    let doc: serde_json::Value =
        serde_json::from_str(include_str!("../../../../protocol/errors.json"))
            .expect("protocol/errors.json parses");
    let by_name: Vec<(&str, &str)> = vec![
        ("AUTHENTICATION_FAILED", codes::AUTHENTICATION_FAILED),
        ("AUTHORIZATION_FAILED", codes::AUTHORIZATION_FAILED),
        ("NOT_FOUND", codes::NOT_FOUND),
        ("INVALID_ARGUMENT", codes::INVALID_ARGUMENT),
        ("INVALID_QUERY", codes::INVALID_QUERY),
        ("CONFLICT", codes::CONFLICT),
        ("VERSION_MISMATCH", codes::VERSION_MISMATCH),
        ("TIMEOUT", codes::TIMEOUT),
        ("CANCELLED", codes::CANCELLED),
        ("RESOURCE_EXHAUSTED", codes::RESOURCE_EXHAUSTED),
        ("UNAVAILABLE", codes::UNAVAILABLE),
        ("INTERNAL", codes::INTERNAL),
        ("PROTOCOL_ERROR", codes::PROTOCOL_ERROR),
        ("DATA_CORRUPTION", codes::DATA_CORRUPTION),
        ("UNKNOWN_ONTOLOGY_CONCEPT", codes::UNKNOWN_ONTOLOGY_CONCEPT),
    ];
    let listed = doc["codes"].as_array().expect("codes is an array");
    assert_eq!(listed.len(), by_name.len(), "sync the code list");
    for entry in listed {
        let code = entry["code"].as_str().expect("code is a string");
        let constant = by_name
            .iter()
            .find(|(name, _)| *name == code)
            .unwrap_or_else(|| panic!("code {code} has no constant mapping in the test"))
            .1;
        assert_eq!(constant, code, "constant for {code} must match exactly");
    }
    assert_eq!(codes::UNKNOWN_TOOL, "UNKNOWN_TOOL");
    assert_eq!(codes::NOT_A_PROGRAM, "NOT_A_PROGRAM");
    assert_eq!(codes::FRAME_TOO_LARGE, "FRAME_TOO_LARGE");
}
