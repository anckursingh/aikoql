//! Ontology diagnostics: one table of stable codes, and diagnostics that never carry stored values.

use aikoql_kernel::knowledge::diagnostics::{
    Diagnostic, Severity, AREAS, DIAGNOSTIC_CODES, SECTIONS,
};
use aikoql_kernel::knowledge::kom::KOID;
use std::collections::HashSet;

#[test]
fn diagnostic_codes_are_unique_and_well_formed() {
    assert!(!DIAGNOSTIC_CODES.is_empty());
    let mut seen = HashSet::new();
    for c in DIAGNOSTIC_CODES {
        assert!(seen.insert(c.code), "duplicate code {}", c.code);
        let parts: Vec<&str> = c.code.split('-').collect();
        assert_eq!(parts.len(), 3, "{}: expected ONT-<AREA>-<NNN>", c.code);
        assert_eq!(parts[0], "ONT", "{}", c.code);
        assert!(AREAS.contains(&parts[1]), "{}: unknown area", c.code);
        assert_eq!(
            parts[1], c.area,
            "{}: area column disagrees with the code",
            c.code
        );
        assert!(
            parts[2].len() == 3
                && parts[2].bytes().all(|b| b.is_ascii_digit())
                && parts[2] != "000",
            "{}: expected a three-digit number from 001",
            c.code
        );
        assert!(!c.summary.trim().is_empty(), "{}: empty summary", c.code);
        assert!(
            !c.remediation.trim().is_empty(),
            "{}: empty remediation",
            c.code
        );
        assert!(
            c.summary.is_ascii() && c.remediation.is_ascii(),
            "{}",
            c.code
        );
    }
    // Codes are append-only: the ones a release has shipped keep their meaning.
    for (code, sev) in [
        ("ONT-CODEC-001", Severity::Error),
        ("ONT-CODEC-002", Severity::Error),
        ("ONT-MIGRATE-001", Severity::Info),
        ("ONT-REL-001", Severity::Error),
        ("ONT-REL-002", Severity::Error),
    ] {
        let row = DIAGNOSTIC_CODES.iter().find(|c| c.code == code);
        assert_eq!(row.map(|c| c.severity), Some(sev), "{code}");
    }
    assert!(Diagnostic::lookup("ONT-NOPE-001").is_none());
}

#[test]
fn a_diagnostic_never_carries_a_stored_value() {
    // A canary that could only appear if stored data leaked into the diagnostic.
    let canary = "canary-7f3e-secret-value";
    let mut koid = [0u8; 16];
    koid[..8].copy_from_slice(&0x5eed_u64.to_be_bytes());
    let koid = KOID(koid);
    for c in DIAGNOSTIC_CODES {
        for &section in SECTIONS {
            for object in [None, Some(&koid)] {
                let d = Diagnostic::new(c.code, object, section).expect("table code");
                assert_eq!(d.code(), c.code);
                assert_eq!(d.severity(), c.severity);
                assert_eq!(d.remediation(), c.remediation);
                let shown = format!("{d} {d:?}");
                assert!(!shown.contains(canary), "{shown}");
                assert!(shown.contains(c.code), "{shown}");
                assert!(shown.contains(section), "{shown}");
                if let Some(k) = object {
                    assert!(shown.contains(&k.to_string()), "{shown}");
                }
            }
        }
    }
    assert!(Diagnostic::new("ONT-NOPE-001", None, "relationships").is_none());
    // The section names a schema key from a fixed list, so stored text can't reach the diagnostic through it.
    let leaked: &'static str = Box::leak(canary.to_string().into_boxed_str());
    for c in DIAGNOSTIC_CODES {
        assert!(
            Diagnostic::new(c.code, Some(&koid), leaked).is_none(),
            "{}",
            c.code
        );
    }
    assert!(SECTIONS
        .iter()
        .all(|s| s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')));
}

/// The validation contract has nine stages; each has its own area, and every area has codes.
/// Governance (stage 7) and compatibility (stage 9) name the decisions a review or a publication
/// refuses or reports.
#[test]
fn every_validation_stage_has_codes() {
    let stages = [
        "STRUCT", "TYPE", "GRAPH", "MAP", "REL", "METRIC", "GOV", "SEC", "COMPAT",
    ];
    for area in stages {
        assert!(AREAS.contains(&area), "{area} is an area");
        assert!(
            DIAGNOSTIC_CODES.iter().any(|c| c.area == area),
            "stage {area} has no code"
        );
    }
    let expect = [
        ("ONT-GOV-004", Severity::Error),
        ("ONT-GOV-005", Severity::Error),
        ("ONT-GOV-006", Severity::Warning),
        ("ONT-GOV-007", Severity::Error),
        ("ONT-GOV-008", Severity::Error),
        ("ONT-COMPAT-001", Severity::Warning),
        ("ONT-COMPAT-002", Severity::Warning),
        ("ONT-COMPAT-003", Severity::Warning),
    ];
    for (code, severity) in expect {
        let row = Diagnostic::lookup(code).unwrap_or_else(|| panic!("{code} is in the table"));
        assert_eq!(row.severity, severity, "{code}");
    }
}
